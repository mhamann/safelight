# Safelight roadmap

A self-hosted, Lightroom-class photo library and raw editor. Rust end to end: a server
that lives next to (or on) network storage, and a browser client compiled to WASM.

## Architecture decisions

| Decision | Choice | Why |
|---|---|---|
| Catalog store | SQLite on the server's **local** disk | SQLite over SMB/NFS corrupts under load (the reason Lightroom refuses network catalogs). Originals can live anywhere. |
| Photo identity | Photo = image, File = location; files keyed by BLAKE3 content hash | Moves are detected as moves, copies across folders/computers are one photo, metadata never splits. |
| Originals | Never written to | All generated data lives in `<catalog>.previews/` next to the database. |
| Raw decoding | `rawler` (pure Rust; dnglab's engine) | Covers CR3/NEF/ARW/DNG/...; can also *write* DNG for optional archival conversion. |
| Commands & events | WebSocket, `postcard`-encoded types from `safelight-core` | One Rust definition of every message on both ends, no codegen. Switch to protobuf only if a non-Rust client appears. |
| Pixels | Plain HTTP/2 (thumbnails, previews, proxies) | Browser caching, parallel fetches, range requests. Never push image bytes through the socket. |
| Image pipeline | One `wgpu` pipeline crate, compiled to WASM (WebGPU, WebGL2 fallback) and native | Live preview in the browser and full-res export on the server run the *same* shaders, so they can't drift. |
| UI | Leptos (DOM) for chrome; a `wgpu` canvas for the image | DOM gets text input, scrolling, accessibility right; the GPU does the heavy lifting. |

## Stage 0: Foundations ✅

- Cargo workspace: `safelight-core` (shared, WASM-safe types), `safelight-decode`,
  `safelight-catalog`, `safelight-cli`.
- Tests run on synthetic images; set `SAFELIGHT_SAMPLES=<dir>` to also run against real
  camera files.

## Stage 1: Catalog engine ✅ (core done)

Done:
- Schema v1 with migrations (`PRAGMA user_version`), WAL mode.
- Roots (local or network folders), nested-root protection, offline-root safety (an
  unmounted share is an error, never "everything was deleted").
- Scanner: parallel read → BLAKE3 → metadata → embedded preview → 512/2048px JPEGs, one
  read per file. Incremental by size+mtime; moves, duplicates, in-place edits, missing
  and recovered files are all reconciled.
- Metadata: capture time (+subseconds, offset), camera, lens, exposure, GPS, embedded rating.
- Ratings, pick/reject flags, color labels, titles, captions.
- Hierarchical keywords; collections with groups; full-text search (file/folder names,
  camera, lens, keywords, collections, captions, dates incl. month/season words).
- Lightroom Classic import: ratings, flags, labels, captions, keywords, manual
  collections (read-only, `immutable` open; safe while Lightroom runs).
- CLI: `add`, `scan`, `ls` (filters + search), `show`, `preview`, `rate`, `flag`,
  `label`, `caption`, `keyword`, `collection`, `dupes`, `stats`, `import-lightroom`.

Benchmarks (M2 Max, local SSD, 1,215 photos / 22 GB, mostly DNG):
- first import 4.3 s (5.1 GB/s, I/O-bound); no-change rescan 10 ms.

Remaining for Stage 1:
- [x] XMP sidecars: read on import; optionally write ratings/keywords back for interop. *(Stage 7 Slice AJ.)*
- [x] Videos (MOV/MP4): catalog with poster frames. *(Stage 7 Slice AG.)*
- [x] Smart collections. *(Stage 7 Slice AH.)*
- [x] Filesystem watcher (`notify`) so new imports appear without a manual scan. *(Stage 7 Slice AE.)*
- [x] HEIF/AVIF decode (phone photos). *(Stage 7 Slice AF.)*
- [ ] Bounded worker memory for low-RAM NAS boxes (cap concurrent full-size decodes).
- [ ] Report the rawler DNG `dummy`-decode issue upstream (see Findings).

## Stage 2: Server, client, protocol ✅ (core done)

Done:
- `safelight-protocol`: shared request/response/event types, `postcard` over a binary
  WebSocket; previews over plain HTTP with `?r=<rev>` URLs served `immutable`.
- `safelight-server` (axum): pool of SQLite read connections + one writer, so browsing
  never waits behind edits; background rescans on their own connection with progress
  events; every edit is broadcast so all open clients update live. `safelight serve`.
- `safelight-web` (Leptos → WASM, 230 KB gzipped): virtualized grid (only visible rows in
  the DOM), loupe that shows the cached thumbnail instantly and fades in the 2048 px
  preview while prefetching neighbors, folder tree (subtree counts, collapsible),
  collections, keywords, search, rating filter, sort, thumbnail size, inspector with
  metadata, ratings/flags/labels, keyword and collection editing.
- Keys: arrows, Home/End, G/E/Space/Enter/Esc views, 0–5 rating, 6–9 labels, P/X/U flags,
  Shift+key to apply and advance, `/` search, ⌘A select all; ⌘/⇧-click selection.
- Optimistic edits (instant locally, confirmed by the server event); automatic
  reconnect with resync; deep links (`#/photo/59`).
- Verified end to end: server integration test (two clients, live sync, caching
  headers, rescan) plus a DevTools-driven browser run against the real library.

Remaining for Stage 2:
- [x] **Authentication**: Argon2id passwords; random session tokens in `HttpOnly;
      SameSite=Lax` cookies (only their BLAKE3 hash is stored); 30-day sliding expiry;
      per-IP lockout after 5 failures; constant-time-ish unknown-user handling; Origin
      checks on login/logout/setup and the WebSocket; first account creatable only from
      the server's own machine (not via a proxy) or with `safelight user add`; logout
      and password changes revoke open WebSockets; `Secure` cookies behind HTTPS proxies.
- [x] Session list + "sign out other devices" in the UI; per-user permissions (viewer vs. editor). *(Stage 7 Slice AK.)*
- [x] Embed the built web app in the server binary (single-file deploy). *(Stage 7 Slice AD.)*
- [x] Filmstrip (Stage 4, Slice D). Compare/survey views (side-by-side culling) build on it.
- [x] Page grid results for very large libraries (>100k) instead of one response. *(Stage 7 Slice AL.)*
- [x] Phone layout. *(Stage 7 Slice AB.)*
- [x] Exclude-folder setting (e.g. app cache folders like `LightCraft Library/thumbs`). *(Stage 7 Slice AE.)*

## Stage 3: Raw pipeline ✅ (core done)

Done:
- `safelight-pipeline`: `color` + `develop` are pure math (compile to WASM, no I/O) and
  are the reference the Stage 4 GPU shaders must match; `raw` (native) decodes via
  rawler: black/white scaling, demosaic (half-size superpixel for previews, PPG at full
  resolution, X-Trans bilinear, linear DNGs), default crop, DNG `BaselineExposure`.
- Default look: camera-space white balance → clip (blown highlights stay neutral) →
  dcraw-style camera matrix into linear Rec.2020 → exposure → saturation (all linear
  steps fused into one 3×3) → linear sRGB → highlight shoulder that reaches white
  exactly at sensor saturation → sRGB → mild S-curve (one LUT).
- Previews: raws whose embedded JPEG is smaller than 2048 px are developed by Safelight
  (`--previews when-small`, default; `always`; `embedded`), downscaled in linear light
  before developing. `safelight previews` rebuilds them. Full library (1,014 raws):
  45 s first import on an M2 Max, dominated by raw decompression.
- Export: `safelight export` and `GET /export/{id}` (inspector buttons): full-res JPEG
  with EXIF (capture time, camera, lens, exposure, GPS), resized JPEG, 16-bit TIFF.
  18 MP in 0.4 s, 45 MP in 0.9 s. At most two concurrent server exports (memory).

Remaining for Stage 3:
- [x] Proxy format experiment (`examples/proxy_lab.rs`): 2560 px scene-linear camera RGB,
      developed with a harsh edit (+2.5 EV, contrast 0.9, saturation 1.3) vs full precision:

      | format | size | mean err | >2 levels | notes |
      |---|---|---|---|---|
      | f16 + zstd | ~21 MB | 0.02 | 0% | lossless in practice; too big to ship per photo |
      | log12 + zstd | ~18 MB | 0.08 | ~0% | barely smaller |
      | **log10: JPEG (top 8 bits) + zstd residual** | **~8 MB** | **0.3** | **0.2–1.3%** | browser decodes the JPEG natively |
      | log8 JPEG (Lightroom smart-preview style) | ~1 MB | 4–6 | 44–53% | blotchy chroma + banding when pushed |

      **Recommendation for Stage 4:** log10 split proxies, generated on demand when a photo
      is opened in Develop and kept in a size-capped LRU cache (not for every photo: ~8 MB
      each). For slow remote links, render edits on the server instead (same pipeline,
      native) and stream JPEGs. Revisit JPEG XL (high bit depth, ~2–3 MB) if a pure-Rust
      encoder appears; today it needs libjxl (C++).
- [x] Card import: `safelight import <card> --to <library> [--dng] [--dry-run]` copies (or
      converts proprietary raws to lossless DNG) into `YYYY/YYYY-MM-DD/`, verifies every
      write by re-hashing before the final rename, never overwrites (suffixes instead),
      skips anything already imported (source hashes remembered across DNG conversion),
      then catalogs. Converted DNGs open in Apple's raw engine and are ~7% smaller.
- [x] Import from the web UI: Import dialog with a server folder browser, camera cards
      detected automatically (any mounted volume with `DCIM`), destination limited to
      existing libraries, DNG option, dry-run preview, background import with progress
      events. Verified end to end in headless Chrome with real CR3s.
- [x] Highlight reconstruction: dcraw "blend" (lightness from unclipped data, chroma
      limited to clipped), default on; shoulder ends at a fully blown pixel's level.
      Recovers gradation where only some channels clip (sky/cloud edges, warm highlights).
- [x] Demosaic evaluated at 100% against Apple's raw engine on R5 detail (brick, window
      mullions, steeple): PPG resolves the same detail with no zipper/maze/false color.
      The visible gap is sharpening, not demosaic → default capture sharpening in Stage 5.
      RCD/AMaZE only if artifacts show up on other cameras.
- [x] sRGB ICC v2 profile (generated in code, ~2.6 KB) embedded in JPEG exports; a
      ColorSync conversion to Apple's sRGB changes 0 pixels.
- [x] EXIF and ICC in 16-bit TIFF exports (read correctly by macOS ImageIO and Pillow).
- [x] Previews reflect Lightroom crops/edits since the develop-settings import (Stage 5
      Slice D).

## Stage 4: Develop v1

### Slice A: server-rendered editing ✅

- Settings (all 0 = Safelight's default look, Lightroom-like ranges): white balance as
  temperature/tint (Kang 2002 Planckian locus, Adobe's 3000-units-per-Duv tint scale,
  plus as-shot → K/tint estimation), exposure, contrast, highlights, shadows, whites,
  blacks, vibrance (spares saturated colors), saturation; highlight blend/clip.
- `RenderPlan`: per pixel `wb → clip/blend → cam→working(·gain) → vibrance →
  working→sRGB(·saturation) → shoulder → tone LUT`. Every tone control is baked into one
  4096-entry LUT built by shared Rust code: the GPU path will sample the same table, so
  tone rendering can't drift between CPU and GPU.
- JPEG/PNG sources develop too (decoded to linear sRGB); the default look leaves them
  unchanged (±1 level).
- Catalog: `develop` (current edit) + append-only `develop_history`; previews and exports
  use each photo's edit; grid items carry `edited`.
- Server: `GetDevelop`/`SetDevelop` (protocol v3), `GET /render/{id}?w=&s=` with an LRU of
  decoded scenes (2560 + 1280 px). R5 45 MP: 309 ms cold, **15 ms** warm at 1280 px,
  53 ms at 2560 px. Saving regenerates previews in the background.
- Web: Develop view (`D`), live sliders (latest-wins rendering: 1280 px while dragging,
  2560 px when settled, auto-save after 700 ms of rest), mired-spaced Kelvin slider,
  As Shot, double-click a label to reset, before/after (`\`), copy/paste settings
  (⌘⇧C/⌘⇧V, onto the selection), edited badge in the grid. Verified in headless Chrome.

### Slice B: GPU editing in the browser ✅

- Editing proxies (`pipeline::proxy`, `GET /proxy/{id}`): 2560 px scene-linear camera
  RGB as 10-bit log codes, top 8 bits in a q95 JPEG + zstd residual against the decoded
  JPEG, color description and orientation baked in. ~8 MB; every sample reconstructs to
  its exact code. Both sides decode the JPEG with zune-jpeg's scalar path and the header
  carries a hash of the decoded plane, so a decoder mismatch is detected, not silently
  wrong. Built on demand from the scene cache (~150 ms after the decode), cached on disk
  by content hash + orientation in `<catalog>.proxies/` with an LRU cap (`--proxy-cache-mb`,
  4 GB default), served with an ETag (304 on revisit) and never re-gzipped.
- `safelight-gpu`: `RenderPlan::pixel` ported to WGSL. Everything that isn't per-pixel
  (white balance, matrices, the 4096-entry tone LUT) is computed by the same Rust
  `plan()` and uploaded (uniform block + `r32float` texture); source is `rgba16float`.
- Golden tests on a real GPU (Metal here; skipped without an adapter): synthetic scenes
  (14-stop gradients in every hue, clipped areas, raw + sRGB color) and 11 real raws ×
  9 edits (harsh, tone extremes, vibrance, grayscale, tungsten WB, clip mode...).
  **Worst difference: 1 level, on ≤0.002% of samples.**
- Web: Develop paints from the server first (~200 ms), downloads + decodes the proxy
  (R5/6D DNG: 7.9 MB, ~200 ms download on LAN, ~200 ms WASM decode) and switches to
  the GPU at ~600 ms. Slider moves then draw on the next animation frame with no
  network traffic (18 drag steps in 18 frames, zero server renders). Falls back to
  server rendering without WebGPU, on proxy/GPU errors, and while a proxy downloads
  (so a slow link degrades to Slice A, never to a blank view); clicking "Rendering:"
  switches (remembered per browser). Verified in headless Chrome (Apple Metal): GPU vs
  server screenshots of the same edit differ by 0.6–1.6 levels on average, ≤10 max
  (the server image is a q88 JPEG).
- WASM grew 1.15 → 1.7 MB (wgpu, zune-jpeg, ruzstd).

### Slice C: the rest of the Develop panel ✅

- [x] Live histogram (RGB, additive like a camera's) with shadow/highlight clipping
      warnings. GPU path: a compute shader runs the same `develop()` as the fragment
      shader over every 2nd pixel with workgroup-local atomic bins, read back
      asynchronously (latest-wins). Golden-tested against a CPU histogram of the
      reference render (distance < 0.1%). Server path: from the displayed image.
- [x] Undo/redo (⌘Z / ⌘⇧Z, buttons): per-session stack of saved states; unsaved
      changes undo to the last save first. History panel (server's append-only
      history, newest first, current step highlighted; click to go back) and named
      snapshots per photo (protocol v4, migration 006).
- [x] Presets: saved settings + which groups to apply (white balance, exposure,
      tone, presence, highlight mode; default leaves WB and exposure alone), shared
      by all clients (`PresetsChanged`). Sync: apply chosen groups of the current
      settings to the other selected photos (`ApplyDevelop`, merges per photo, one
      transaction). Only photos that actually change get history entries and preview
      rebuilds.
- [x] Proxy decode in a Web Worker (`proxy-worker`, 475 KB): no main-thread long
      tasks while a photo loads (was one ~250 ms task); pixels are transferred, not
      copied. Falls back to main-thread decode if the worker can't start.
- [x] 100% zoom: click a spot (or `Z` for the center), drag to pan, click to return.
      The server decodes the photo at full resolution (PPG; one photo cached, freed
      on the next) and renders just the visible region at one image pixel per device
      pixel, so edits stay live while zoomed. 18 MP DNG: first zoom 0.5 s, pan
      ~0.27 s, re-render after a slider move ~0.13 s.

### Slice D: filmstrip ✅

- [x] Strip of thumbnails under Loupe and Develop (spanning the Develop panel too),
      showing exactly the grid's scope and order, labelled with the source, search and
      rating filter, plus "position / total · N selected". `F6` or the ▾ button
      collapses it; remembered in localStorage.
- [x] Virtualized horizontally with the grid's visible-range math (`util::visible_span`):
      25 cells in the DOM for 1,215 photos. Thumbnails are the grid's cached previews;
      badges come from the shared `ThumbMeta`. A `ResizeObserver` keeps the window
      right as panels come and go.
- [x] Click focuses; ⇧-click selects a range; ⌘-click toggles selection. Outside the
      grid, ⌘-click keeps the photo on screen focused and selected (as in Lightroom),
      so "Sync to N…" counts the added photos. Vertical wheel scrolls sideways; ←/→,
      Home/End keep the focused cell in view, re-centering only near an edge (40
      steps → 10 scrolls).
- [x] Develop prefetches both neighbors 350 ms after the focus rests (`GetDevelop`
      warms the scene cache; the proxy lands in the HTTP cache): the next photo is on
      the GPU in ~0.21 s.
- [x] Fixed: an edit made less than 700 ms before switching photos, or before leaving
      Develop, was dropped. The pending save is now sent at once on focus change and
      on unmount; late timers and async callbacks use `try_` accessors so they can't
      panic after Develop closes.
- [x] Headless-Chrome acceptance: all of the above, plus wheel scrolling at a steady
      16.7 ms/frame with no long tasks.
- *(Compare and survey views, dragging photos onto collections: Stage 7 Slice AM.)*

### Slice E: local tone mapping (process version 2) ✅

- [x] `DevelopSettings.process`: edits saved before it existed read as version 1 and
      keep their look; new edits are version 2. With Highlights and Shadows at 0 the
      versions render identically, so unedited photos and v1 edits are untouched.
      Develop shows "Update to v2" on v1 edits. Presets and Sync carry the version with
      the tone group. Protocol v5.
- [x] Version 2 Highlights/Shadows scale each pixel by a gain chosen from its
      neighborhood's brightness (`pipeline::local`): a self-guided filter on a 256 px
      copy of log luminance (radius 12, ε 0.16 EV²) gives per-pixel coefficients that
      are upsampled and applied to every full-resolution pixel (fast guided filter), so
      edges stay sharp at any size and texture keeps its ratios. Shadows +100 = up to
      +2 EV in the darkest neighborhoods; Highlights −100 = −1.5 EV at the top.
- [x] Same math everywhere: the CPU tabulates the gain (2048 entries, < 0.02% off);
      the WGSL shader computes it exactly from an `rg32float` coefficient texture.
      Golden tests: within 1 level on 10 real raws for new local cases plus a v1 case.
      The browser's proxy worker computes the guide (~2 ms); the server caches one per
      photo and uses it for 100% zoom regions, so a zoomed crop matches the fit view
      (tested: crop vs whole within 1 level). 2560 px server render 17–19 ms (v1:
      11 ms).
- Tried and rejected: weighing highlights by max(pixel, neighborhood) to suppress
      halos. It flattened textured highlights (lit foliage) more than it helped.
- Also: Develop has a deep link (`#/develop/{id}`) like Loupe's.

### Slice F: 100% zoom on the GPU ✅

- [x] `GET /proxy/{id}/region?r=x,y,w,h`: the visible region of the cached
      full-resolution decode, as a proxy tile (scene-linear, orientation baked in). The
      zoom view loads it through the proxy worker into its own GPU canvas and renders
      it with the whole photo's tone guide (`Source.rect`), so local tone matches the
      fitted view. Edits while zoomed are GPU frames with no server work (18 exposure
      steps: 0 requests). Server JPEG rendering remains the fallback (no WebGPU, or a
      tile fails).
- [x] Timing, 18 MP DNG at DPR 2 (2120×1620 tile): first zoom 0.53 s, including the
      full-resolution decode; pan 0.34 s. Same framing as server zoom (best alignment
      at 0 px offset). Pixels differ by 2–4 levels on average, from compression noise
      in the two transports at 1:1.

### Then
- [x] ~~Halo control for extreme local settings against busy edges (foliage on sky):
      multi-scale base or a per-edge blend toward the global response.~~ Not needed:
      Highlights −100 / Shadows +100 on the sample raws show no real halos.

## Stage 5: Develop v2 ✅

Done, in order: crop & straighten → auto tone → sharpening & noise reduction →
Lightroom develop settings → DCP camera profiles → lens corrections (Adobe LCP) →
Lightroom preset (`.xmp`) import. What Lightroom edits still can't carry over (counted
on the real catalog): tone curves, HSL, clarity/texture/dehaze, masks, spot removal,
color grading. These are candidates for Stage 6.

### Slice A: crop & straighten ✅

- [x] `DevelopSettings.crop` (`pipeline::geometry::Crop`): edges in the rotated frame
      as fractions of the upright photo, plus a straighten angle (±45°). Applied after
      develop and EXIF orientation, bilinear, 8- or 16-bit: previews (developed at
      `edge / coverage` so a crop still fills them), exports and `/render`. The look
      never depends on the framing. `constrained()` keeps the corners on the photo:
      it slides the crop back first and shrinks it only if it still doesn't fit.
- [x] Develop never re-renders for crop edits. The image is always the whole render,
      placed by `crop_view::Framing` (rotated about its center, clipped to the crop),
      so GPU and server paths both just work. The crop tool (`R`, or Crop → Edit) shows
      the whole photo under a dimmed crop box: 8 handles, drag inside to move,
      rule-of-thirds guides, Straighten slider (keeps the hand-set crop as its base,
      so returning to 0° restores it), aspect presets (Free, Original, 1:1, 4:5, 5:7,
      2:3, 16:9; they follow the crop's orientation), Reset; `Esc`/`R`/Done to finish.
      Click-to-zoom maps through the framing. "Crop & straighten" is a Sync/preset
      group, off by default. Protocol v6.
- [x] Headless Chrome: handle drag, move, 4° straighten (no blank corners), framing
      aspect = crop aspect (0.379), click-to-zoom on the cropped view, filmstrip
      thumbnail re-rendered cropped (341×512 → 194×512).
- ~~Not yet: the 100% zoom view shows the uncropped, unrotated photo; the histogram
      covers the whole photo, not just the crop; no straighten-by-drawing-a-line
      tool.~~ All three done in Stage 6 Slice V.

### Slice B: auto tone & auto white balance ✅

- [x] Auto tone (`pipeline::auto`) searches the pipeline instead of modelling it. On
      a 256 px copy rendered with the real pipeline, local tone included, it bisects
      each control in turn. Exposure puts the median at 0.42, but at most a stop past
      where the bright subjects (97th percentile) reach 0.92, so low-key photos stay
      low-key. Highlights brings the brights back to 0.92, and anything clipping.
      Shadows lifts the 5th percentile to 0.08 (≤ 60). Whites reach toward 0.94
      without clipping. Blacks set the 0.5th percentile at 0.03 (≥ −30). Pixels blown
      at the sensor are ignored: no setting changes them. About 20–50 ms on the
      server's cached 1280 px scene.
- [x] Auto white balance: refine from the camera's as-shot toward pixels that are
      gray under the current estimate (chroma < 0.12), falling back to gray world when
      under 2% are. Not weighted by brightness: a pale blue shirt otherwise warms the
      whole photo (one sample went to 13,100 K). Guards: tint within ±20 and
      temperature within ±110 mireds of the camera's. On the 11 sample raws it fixes a
      yellow tungsten cast (5,050 K → 3,400 K) and otherwise stays near as-shot.
- [x] `Request::Auto { id, settings, white_balance, tone }` returns
      `AutoSettings`; nothing is saved until the edit is (undoable like any edit).
      "Auto" buttons on the White balance and Tone headers. Protocol v7.

### Slice C: sharpening & noise reduction ✅

- [x] `DevelopSettings.detail` (`pipeline::detail`): Sharpening amount/radius/
      masking, Luminance and Color noise reduction. One neighborhood pass over the
      developed image (luma/chroma split, BT.709). Color NR is a chroma bilateral
      keyed on luma similarity, so colors don't bleed across edges. Luma NR is a
      bilateral on luma. Sharpening is an unsharp mask on luma, optionally masked to
      edges. Off by default, so existing looks don't change.
- [x] Sized in full-resolution pixels and scaled to each render (`scale` = render ÷
      full long edge); parts that fall under 0.3 px are skipped. As in Lightroom,
      detail is judged at 100%. Applied after develop and before orientation/crop in
      previews, exports, `/render` and zoom regions.
- [x] GPU: `detail.wgsl` as a second pass over an 8-bit intermediate (only when
      active). Zoom tiles run it at scale 1, the fitted proxy at proxy ÷ full. Golden
      tests within 2 levels on < 0.05% of samples: the neighborhood pass stacks the
      develop pass's one-level differences. GPU vs server zoom with detail on: mean
      1.6 levels.
- [x] "Sharpening & noise reduction" is a Sync/preset group (on by default, as part
      of a look).
- Later: a detail-preserving luma NR (non-local means / wavelets) for very high ISO;
      demosaic-aware sharpening.

### Slice D: Lightroom develop settings ✅

- [x] `safelight import-lightroom` now brings edits too (`catalog::lightroom_develop`).
      It parses Lightroom's Lua develop records and maps white balance (Kelvin/tint
      for raws), the PV2012 Basic panel (onto process version 2: Lightroom's
      Highlights/Shadows are local too), presence, and sharpening/NR where they differ
      from Lightroom's defaults (its default 40 sharpening / 25 color NR isn't treated
      as an edit). Photos that already have a Safelight edit keep it
      (`--overwrite-develop` to replace). Each import is a history step ("Imported
      from Lightroom"). Previews of imported edits are rebuilt; `--no-develop` skips
      all of this.
- [x] Adjustments with no equivalent are counted per kind and printed. On the real
      catalog (1,361 photos, 1,017 matched): 171 edits imported; not carried over:
      lens corrections 66, HSL 28, clarity 20, tone curve 20, texture 19, masks 5,
      spot removal 2, color grading 1. 12 s including preview rebuilds.
- Approximate by nature: values carry over 1:1, but the engines differ. White
      balance in particular uses Safelight's own temperature model rather than
      Lightroom's camera profiles, so a custom Kelvin renders a little differently
      (DCP profiles, Slice E, close most of that gap). Crops aren't mapped yet (none
      in the test catalog to verify Lightroom's crop coordinates against).

### Slice E: camera profiles (DCP) ✅

- [x] `pipeline::dcp`: reads DNG camera profiles, from `.dcp` files or embedded in
      DNGs (TIFF IFD0 tags): dual-illuminant forward matrices, hue/sat maps, look
      table. Matrices and maps are interpolated in mireds by the white balance's
      temperature. Hue/sat/look tables follow the DNG SDK's `RefBaselineHueSatMap`
      (HSV in linear ProPhoto, trilinear), except that values above 1 keep their scale
      instead of clipping.
- [x] `raw::decode` attaches the camera's profile: the DNG's embedded one (Adobe
      Standard in every sample), else Adobe's installed DCP for the model (Adobe's
      Camera Raw folder or `SAFELIGHT_DCP_DIR`; cached per model; Canon US names
      aliased: Rebel T5i → 700D). Safelight doesn't ship Adobe's profiles.
- [x] `DevelopSettings.profile`: Safelight (default, unchanged) or Camera ("Adobe
      Standard" in the Profile menu, disabled when there's none). Camera color drops
      Safelight's extra base saturation; Safelight's tone curve applies to both (the
      Adobe default curve isn't in the profile). *(Since Slice U, the camera profile
      gets Camera Raw's default curve instead.)* Travels with the presence group.
      Lightroom imports pick Camera, and report profiles other than Adobe Standard.
- [x] GPU: tables as `rgba32float` textures (re-uploaded per plan since the hue/sat map
      depends on white balance), the same HSV math in WGSL. The browser fetches
      `/profile/{id}` (postcard) with the proxy, and zoom tiles reuse it. Golden
      tests within 1 level on all 11 sample raws (DNG embedded and CR3 via installed
      DCP) and a synthetic profile with a 3D look table. GPU vs server in the browser:
      mean 0.9 levels. Protocol v9.

### Slice F: lens corrections ✅

- [x] `pipeline::lens`: reads Adobe lens profiles (`.lcp`, the 3,656 Lightroom
      installs; Safelight doesn't ship them) and indexes them by EXIF lens name.
      Distortion is interpolated between the nearest measured focal lengths, and
      vignetting also picks the nearest aperture (preferring raw profiles and far
      focus). Corrections follow Adobe's camera model: radial distortion and a radial
      vignette gain, normalized by focal length around the optical center. They are
      applied to the scene-linear sensor image before develop, and barrel corrections
      zoom just enough to leave no blank edges. Raw files only (rendered files were
      usually corrected in camera).
- [x] `DevelopSettings.lens_correction` ("Lens corrections" checkbox naming the matched
      profile, e.g. "Canon EF-S 18-55mm f/3.5-5.6 IS STM"; disabled without one). The
      server keeps a lazily built corrected variant of each photo's scenes, full-res
      zoom scene and proxy (`?lens=1`, separate cache key). The browser reloads the
      proxy when the box changes (0.5 s), so the GPU path needs no warp. Previews and
      exports correct too. Sync/preset group "Lens corrections". Lightroom's "Enable
      Profile Corrections" maps onto it. Protocol v10.
- [x] Browser: GPU vs server with corrections on, mean 1.6 levels.
- Not yet: chromatic aberration (LCP has the model), amount sliders, manual
      corrections, lensfun's database for lenses Adobe lacks. *(Chromatic aberration,
      element-spelled profiles and other sensor sizes: Stage 6 Slice W.)*

### Slice G: Lightroom / Camera Raw presets ✅

- [x] `.xmp` presets parse into the same table as Lightroom catalog records
      (`crs:` attributes, tone-curve point sequences, localized name/group) and map
      through the same code. Groups come from the fields the preset sets, so applying
      it leaves the rest alone (granularity is Safelight's groups: a preset setting
      only Blacks still sets the tone group). "Convert to Grayscale" maps to full
      desaturation; the B&W channel mixer isn't carried over.
- [x] `safelight import-presets <files or folders>`, and "Import…" in Develop's
      Presets panel (reads the `.xmp`s in the browser; `ImportPresets` →
      `PresetsImported`, everyone gets `PresetsChanged`). Presets with nothing
      applicable are skipped, and unsupported adjustments are listed. Adobe's
      built-ins: 57 imported, 15 skipped (pure curve / grain / default presets).
      Protocol v11.

## Stage 6: Advanced

Order: curves & color mixer → clarity/texture/dehaze → local masks (gradient, radial,
brush) → AI subject/sky masks (ONNX) ✅ → HDR merge, panorama → AI denoise. The first
two close the most common gaps in Lightroom edits (counted on the real catalog).

### Slice A: point curves & color mixer ✅

- [x] `pipeline::adjust`. Curves: master plus R/G/B point curves in display units,
      monotone cubic (Fritsch–Carlson, no overshoot), folded into the tone LUT, which
      is now per-channel (`rgba32float` on the GPU), so they cost nothing per pixel.
      Color mixer: 8 bands (red … magenta) of hue (±30°), saturation and luminance
      (±1 EV × saturation, so grays never move), blended between the two nearest
      bands, in linear working space after vibrance.
- [x] GPU: same math (`apply_hsl`, per-channel LUT lookups); golden tests within 1
      level on all sample raws. Browser GPU vs server: 0.7 levels.
- [x] Develop: a curve editor (SVG; click to add, drag, double-click to remove; RGB/R/
      G/B tabs with the other curves faint; per-curve reset) and a Color mixer panel
      (Hue / Saturation / Luminance tabs). "Point curves" and "Color mixer"
      Sync/preset groups.
- [x] Lightroom: `ToneCurvePV2012*` points and HSL adjustments now import (catalog
      edits and `.xmp` presets). Identity curves count as no curve, and a camera
      profile alone isn't an edit (untouched photos stay untouched). Real catalog: 237
      edits now carry over. Left unmapped: clarity 20, texture 19, masks 5, spot
      removal 2, color grading 1, parametric curve 1. Protocol v12.

### Slice B: clarity & texture ✅

- [x] Clarity: mid-tone local contrast through the local tone path. Each pixel's
      log-luminance deviation from the tone guide's edge-aware base, clamped to
      ±2 EV and weighted to mid-tones (1 − (2t − 1)²), is scaled by up to ±0.8 EV per
      EV. The CPU tabulates the weight next to the shadows/highlights gain; the GPU
      computes it exactly. Works in both process versions.
- [x] Texture: fine-detail contrast in the detail pass, a σ 2.5 px (full-res) band of
      luma, ±0.8 of it (negative smooths). Stored with Detail, shown under Presence
      like Lightroom.
- [x] Lightroom `Clarity2012` / `Texture` import (catalog edits and presets). Golden
      tests within 1 level for clarity, and within the detail pass's 2-level
      allowance with texture.

### Slice C: dehaze ✅

- [x] Dark-channel prior at the tone guide's resolution. The haze color is the mean
      of the haziest 0.1%, the dark channel a 13 px min-filter of `min(RGB / A)`, and
      transmission `1 − 0.95·dark` refined by a guided filter against linear
      luminance. Its coefficients ride in the guide (now `rgba32float`: tone a, b,
      haze a, b), so full-resolution transmission is `ha·Y + hb` per pixel. Dehaze
      inverts `I = J·t + A(1 − t)` in camera RGB before white balance (WB-
      independent). Negative values blend toward the haze color.
- [x] GPU identical (golden within 1 level), worker sends the 4-channel guide and
      the haze color. Presence slider; Lightroom `Dehaze` imports. Browser GPU vs
      server 0.9 levels. Protocol v14.
- What Lightroom edits still can't carry over: masks, spot removal, color grading,
      parametric curves. Next: local masks.

### Slice D: linear & radial masks ✅

- [x] `pipeline::masks`: up to 8 masks per photo, each with exposure, contrast (a power
      curve on luminance around mid-gray), temperature/tint (working-channel gains)
      and saturation, weighted per pixel and summed. Linear masks go from full effect
      at the start to none at the end (smoothstep). Radial masks are ellipses with
      rotation, feather and invert. Geometry lives on the displayed, uncropped photo.
      A `MaskFrame` (affine, pixel → display long-edge units) covers EXIF
      orientation and partial renders (zoom tiles, server regions), so the same masks
      land in the same place everywhere. Scenes now carry the display orientation
      (JPEGs included) for that.
- [x] GPU: frame and masks as uniforms (4 vec4 each), the same math. Golden within 1
      level. Browser on a rotated, cropped photo: GPU vs server 0.6 levels.
- [x] Develop: a Masks section ("+ Linear" / "+ Radial", then drag on the photo),
      mask list, per-mask sliders (+ feather/angle for radial), invert, delete. An
      overlay with Lightroom-style start/middle/end lines or ellipse and inner
      feather ring, with draggable handles (endpoints, move pin, radii). It maps
      through the crop framing, so it works with crops and straightening. The
      "Masks" Sync group is off by default. Protocol v15.
- Next: brush masks, mask overlay tint, more local adjustments (highlights/shadows,
      clarity, dehaze). (Lightroom gradient/radial import: the real catalog's masks
      are AI (`Mask/Image`, 9) and brush (`Mask/Paint`, 4), so that waits on those.)

### Slice E: brush masks ✅

- [x] `MaskShape::Brush { strokes }`. A stroke is a display-space polyline with
      radius (long-edge fraction), feather and erase. Strokes are rasterized per
      render into a 512 px alpha map on the display's aspect (capsule distance,
      smoothstep feather, max for paint, min for erase) and sampled bilinearly.
- [x] GPU: an 8-layer `r32float` texture array, one layer per mask slot, repainted
      only when that mask's strokes change (so slider drags stay one draw call).
      Golden within 1 level. Browser GPU vs server 0.6.
- [x] Develop: "+ Brush" starts painting (strokes thinned to ¼ radius), with
      Paint/Erase toggles, Alt to erase, size and feather, a cursor ring, and strokes
      shown as translucent red (erase dashed). Protocol v16.

### Slice F: subject & sky masks ✅

- [x] `MaskShape::Detected { target, strokes }`: what a detector found, plus brush strokes
      painted over it (add, or subtract with Erase/Alt). The detection is not part of
      the edit. Renders attach it (`DevelopSettings::attach_detections`), and attaching
      never makes settings compare as changed. Unattached, the mask covers only its
      strokes.
- [x] `safelight-segment`:
      - **Subject**: U²-Netp (4.6 MB, ~0.5 s) or ISNet (179 MB, ~1.7 s, cleaner edges;
        preferred when installed). Both Apache-2.0, run with pure-Rust `tract` on the
        CPU. The model output is snapped to the photo's edges with a guided filter at
        512 px.
      - **Sky**: no model. It grows from the top edge through smooth, sky-colored pixels
        with gradual color steps (so it passes sunset gradients and stops at horizons
        and trees). Gaps between branches fill by color. Checks for area, top coverage
        and relative brightness turn away most indoor walls.
      - `safelight models [fetch u2netp|isnet]` downloads models with `curl`,
        SHA-256-verified.
- [x] `catalog::detect`: detections are made from the default develop at 512 px, in
      display orientation, keyed by content hash, target, detector and lens
      correction. They're cached as 8-bit maps under `previews/detect/` and the last 24
      are kept in memory. Previews and exports attach them; an export fails rather than
      silently dropping a mask.
- [x] Server: `/render` attaches detections. `GET /detect/{id}/{subject|sky}` returns the
      map (raw for the GPU, or `png=1` with the map as alpha for the overlay); 409 means
      no model is installed.
- [x] Browser: the GPU fetches detections once per photo, target and lens, and paints
      them into the brush alpha layers (repainted only when the detection or strokes
      change). Golden tests: within 1 level on all sample raws. Browser GPU vs server:
      0.36 levels.
- [x] Develop:
      - "+ Subject" / "+ Sky" buttons.
      - A status line: "Finding the subject…", "No sky found", or the server's error,
        e.g. no model.
      - "Show selection" tints what was found (CSS mask).
      - Brush tools to refine the mask. Protocol v17.
- [x] Lightroom: a correction with a single Select Subject / Select Sky mask imports, with
      exposure, contrast, temperature, tint and saturation (local sliders are stored as
      ±1, exposure as ±4 EV, scaled by the correction amount). Real catalog: 1 sky mask
      carried over. Not carried over: people parts (6 Teeth masks) and combined masks.
- Limits:
      - The sky heuristic can take pale walls or murals indoors. It is meant for photos
        that have a sky.
      - Detection works at 512 px, so fine hair edges are soft at 100%.

### Slice G: Lightroom gradient, radial & brush masks ✅

- [x] Every single-component Lightroom mask now imports: `Mask/Gradient` → linear,
      `Mask/CircularGradient` → radial, and `Mask/Aggregate` / `Mask/Paint` → brush.
      Combined masks and people parts are still left out.
      - **Frame:** Lightroom stores geometry on the unrotated image, so the importer
        reads each photo's orientation (`Adobe_images.orientation`: AB=1, BA=2, CD=3,
        DC=4, CB=5, BC=6, AD=7, DA=8) and stored aspect, and maps points with
        `orient_point`.
      - **Radial:** the stored box is decoded back to the ellipse's own width and
        height. That needs the stored aspect when the ellipse is rotated. Width and
        height trade places on 90° photos, and the angle flips on mirrored ones.
        Feather 0–100 → 0–1.
      - **Linear:** full effect at `FullX/Y`, none at `ZeroX/Y`.
      - **Brush:** "d"/"M" dabs become stroke points. `Radius` is a long-edge fraction
        (the same as ours), feather is 1 − `CenterWeight`, and `MaskValue` 0 means
        erase. Flow, density and per-dab tokens are ignored.
      - The formats come from the Lightroom plugin that writes them (its geometry
        encoder is ported into the tests), checked against the real catalog.
- [x] Correction: the 23 `Mask/Ellipse` entries in the real catalog are spot-removal
      circles (`RetouchAreas`), not radial masks. The catalog has none. Its one brush
      correction (5 strokes, a portrait shown `DA`) lands on the forehead and face, as
      painted. It only lowers highlights, which masks don't do yet, so it is reported
      under "mask adjustments other than…".

### Slice H: highlights & shadows in masks ✅

- [x] `LocalAdjust { highlights, shadows }` (−100…100). They work like the global
      process-v2 sliders, keyed on the brightness of the pixel's neighborhood (the
      tone guide's base layer, after exposure and the shoulder), not on the pixel
      itself. So a masked face's shine comes down without flattening skin texture.
      They are weighted by the mask and summed across masks, then added to the mask's
      exposure.
      - `RenderPlan::base_tone` is the same base the global local tone uses. The plan
        now always carries the guide luminance and exposure.
      - A mask with highlights or shadows makes rendering compute the guide, even
        with no global local tone.
- [x] GPU: the same math (mask uniforms carry shadows/highlights, plus a flag for the
      base lookup). Golden within 1 level on all sample raws. Protocol v18.
- [x] Develop: Highlights and Shadows sliders in the mask panel.
- [x] Lightroom: `LocalHighlights2012` / `LocalShadows2012` import (±1 → ±100). The real
      catalog's face brush (`IMG_7114`, highlights −39) now carries over: it changes
      only the brushed forehead, nose and cheeks. Its sky mask (`IMG_7086`) uses local
      color toning, which Safelight masks don't have yet.

### Slice I: spot removal ✅

- [x] `pipeline::spots`. A `Spot` is a destination, a source, a radius, feather,
      opacity and Heal or Clone, on the displayed photo like masks.
      - Spots repair scene-linear camera pixels before develop, in order (a spot can
        copy from an earlier one's repair).
      - **Clone** copies the source.
      - **Heal** copies the source's texture and adds the destination-minus-source
        difference along the edge (48 samples, 3 × 3 means), interpolated inward by
        inverse distance squared: a cheap stand-in for a Poisson solve. The repair
        takes on its surroundings' color and brightness.
      - Repairs come out as `Patch`es (rectangles), so any renderer can apply or
        upload only those.
- [x] Everywhere:
      - Whole-image renders (server, previews, exports) apply spots in `render`.
      - Parts (zoom regions, region proxies) use `crop_spotted`, which works the spots
        out on the whole photo, since a source may lie outside the part. GPU tiles get
        the spots in the URL (`spots=`, postcard hex) and refetch when they change.
      - The browser's GPU path keeps the proxy's own pixels and, when spots change,
        restores the old patch rectangles and uploads the new ones (`patch_source`):
        no full re-upload.
      - Browser GPU vs server: 0.45 levels.
- [x] Develop:
      - A spot tool (`Q`, or Spot removal → Heal). Click a blemish and a source is
        picked automatically: nearby, fully on the photo, with surroundings like the
        spot's and an inside like the spot's surroundings, so skin heals from clean
        skin.
      - Drag the circle (the source follows) or the dashed source circle.
      - `Delete` removes the selected spot; `Esc` or Done leaves the tool.
      - Heal/Clone, Size, Feather and Opacity apply to the selected spot and to new
        ones. "Clear all".
      - "Spot removal" (and "Masks") are now in the Sync/preset group lists.
        Protocol v19.
- [x] Lightroom: circular heal/clone spots import from `RetouchAreas` (ellipse center,
      `SourceX`/`OffsetY`, `SizeX` as a long-edge radius, feather, opacity) or, in
      older catalogs, `RetouchInfo`. They're placed through the photo's orientation.
      Real catalog: all 12 spots on its 2 photos carry over, each sitting on a skin
      blemish and blending in. Generative ("firefly" patch-match) and brushed heals
      can't be redone and are reported.

### Slice J: clarity, dehaze & color in masks ✅

- [x] `LocalAdjust { clarity, dehaze, color_hue, color_saturation }`.
      - Clarity works like the global one (local detail against the tone guide's base,
        weighted to mid-tones).
      - Dehaze adds to the global amount where the mask reaches. It acts in camera RGB
        before white balance, so mask weights are now summed once per pixel, up front
        (`MaskPlan::sum` → `Adjust`, 11 values), and steer dehaze, tone, clarity and
        color.
      - **Color cast:** a hue and an amount. It multiplies toward a pastel of the hue
        (sRGB color-wheel hue, halfway to white, converted to working RGB with
        `SRGB_TO_WORKING`), scaled to luminance 1 so brightness is kept. At 100% that's
        about a stop on one channel. Several masks' casts add as chroma vectors.
- [x] GPU: masks are 5 vec4s each (uniform block 74 vec4s); the shader sums them up
      front. Golden within 1 level on all sample raws.
- [x] New `tests/shaders.rs` validates the WGSL with naga, so a broken shader reports
      naga's message instead of wgpu's bare "parsing error". (This slice's was the
      reserved word `cast`.)
- [x] Develop: Clarity, Dehaze, Color (hue slider with a swatch) and Color amount
      sliders per mask.
- [x] Lightroom: `LocalClarity2012`, `LocalDehaze`, `LocalToningHue` /
      `LocalToningSaturation` import.
      - Every Lightroom mask adjustment in the real catalog now carries over: its sky
        mask gives `IMG_7086`'s overcast sky a gentle blue tone.
      - A first cut reproduced the hue at full saturation and turned that sky magenta.
        That led to the pastel, sRGB-hue definition.
      - Still left out: combined masks (3 photos), color grading (1), parametric
        curve (1), third-party camera profiles (3).
- Protocol v20.

### Slice K: color grading ✅

- [x] `adjust::ColorGrading`: shadows, midtones, highlights and global wheels (hue,
      saturation, luminance), plus blending and balance, like Lightroom's.
      - Each pixel's display-encoded luminance weights the three ranges. They cross
        over at ⅓ and ⅔, moved by balance (±0.2) and blended over a half-width of
        0.05–0.35. The weights always sum to 1.
      - The weighted tints add as chroma vectors and apply as the masks' luminance-
        keeping pastel cast. Luminance is ±1 EV in its range.
      - Applied in working space after the color mixer, before masks.
- [x] GPU: 5 more vec4s (79 total) and the same math, with the cast shared with masks
      (`apply_cast`). Golden within 1 level on all sample raws.
- [x] Develop: a Color grading section with a tab per wheel (each showing its tint),
      Hue (with swatch), Saturation, Luminance, Blending, Balance. A "Color grading"
      Sync/preset group, on by default.
- [x] Lightroom: shadows and highlights keep split toning's names
      (`SplitToningShadowHue/Saturation`, `…Highlight…`, `SplitToningBalance`); the
      rest is `ColorGrade*` (`ShadowLum`, `HighlightLum`, `Midtone*`, `Global*`,
      `Blending`), in catalogs and `.xmp` presets. Hues without saturation are no
      edit. The real catalog's graded photo (`IMG_6543`: shadows +54, midtones +16,
      balance 82) carries over as a gentle lift. Left out of the whole real catalog
      now: combined masks (3 photos), a parametric curve (1), third-party camera
      profiles (3).
- Protocol v21.

### Slice L: parametric curve ✅

- [x] `adjust::Parametric` (in `Curves`): Shadows, Darks, Lights and Highlights
      (−100…100) with three splits, like Lightroom's region curve.
      - Each region adds a cos² bump, centered in the region and reaching into its
        neighbors, of up to ±0.15 (display units). The ends stay fixed.
      - It is folded into the tone LUT before the point curves (kept monotone), so it
        costs nothing per pixel on either renderer.
- [x] Develop: a "Region" block under the curve editor (four sliders; splits folded
      away). Lightroom `Parametric*` import (splits alone are no edit). Real catalog:
      `IMG_6543` (lights −49, splits 10/54/90) carries over.
- The real catalog's remaining gaps are now only People masks (3 photos, "Teeth":
  `MaskSubType` 3, not combined masks as first noted) and third-party camera profiles
  (3). Protocol v22.

### Slice M: HDR merge ✅

- [x] `pipeline::hdr::merge`: 2–9 exposures of one scene → one scene-linear image.
      - **Align:** frames align to the middle exposure by translation, with median
        threshold bitmaps (Ward 2003) on √ brightness, coarse to fine (±64 px), with a
        relative exclusion band so dark frames count.
      - **Measure:** each frame's exposure comes from the median ratio over pixels
        both frames expose well; EXIF isn't trusted.
      - **Merge:** values scaled to the reference, weighted away from clipping and the
        noise floor and toward longer exposures. A frame is dropped where it disagrees
        (> 0.7 EV) with a well-exposed reference (simple deghosting). Where nothing is
        usable, the darkest frame is used for clipped pixels and the brightest for
        black ones.
      - **Normalize:** 1.0 is the darkest frame's clip point, so nothing clips, and
        `BaselineExposure` gains log₂ of the range, so the merge opens looking like
        the middle exposure.
- [x] `hdr::write_dng`: a linear DNG built from the reference raw. It keeps the
      camera, color matrices, white balance and EXIF, and adds an embedded preview
      and thumbnail.
      - 16-bit lossless (LJPEG). In a round trip on a real raw with synthetic
        brackets (−2/0/+2 EV, shifted), 16-bit lossless is 3.6× smaller than 32-bit
        float and about as accurate: 0.26% vs 0.25% error in mid-tones, 6.4% vs 6.3%
        in deep shadows (noise-dominated). Shifts and exposures come back exactly.
      - Safelight reads it back like any DNG (installed profile by camera model).
- [x] `catalog::hdr`: `merge_files` writes `<reference>-HDR.dng` (then `-HDR-2`…)
      beside the reference shot, needing no catalog. `Catalog::merge_hdr` / `add_file`
      add it to the library (rescan of its root; unchanged files are skipped).
- [x] `safelight hdr <photos…>`. Server `MergeHdr` (the merge runs off the database);
      everyone gets `LibraryChanged`. Inspector: with 2–9 photos selected, "HDR from
      N photos" reports e.g. "Made BRK_1-HDR.dng from −2.0 / +0.0 / +2.0 EV".
      Verified in headless Chrome on a throwaway library. Protocol v23.
- *(Rotation/perspective alignment: Slice O. Panorama: Slice N.)*

### Slice N: panorama ✅

- [x] `pipeline::pano::stitch`: 2–30 overlapping frames from a turning camera.
      - **Features:** frames are made upright first. Harris corners on a ~1200 px √
        brightness copy, the strongest 20 per cell of a 10 × 10 grid, each described
        by an 8 × 8 normalized patch from a 32 px window. Matching is both ways, with
        a ratio test of 0.6.
      - **Pairs:** a RANSAC homography per pair (1500 draws, 2.5 px), refit on its
        inliers (normalized DLT). A pair needs ≥ 12 inliers that are at least 20% of
        its matches.
      - **Layout:** the reference is the most-linked frame, and frames join through
        the strongest-link tree. The focal length is the median of Szeliski & Shum
        estimates from the pairwise homographies.
      - **Projection:** cylindrical around the reference (planar if no focal length).
        Each output pixel is a ray onto the reference plane, then through each frame's
        homography. The output is capped at 60 MP and 30,000 px.
      - **Blend:** exposure gains come from overlaps (least squares, reference
        fixed), then a feathered average. The largest fully covered rectangle becomes
        the suggested crop.
- [x] Probe (a camera simulated turning −15°/0/+15° inside a real raw, with exposures
      ×0.9/1/1.15): focal 2294 vs 2333 true, gains 1.111/0.870 (exactly 1/0.9 and
      1/1.15), ~270 inliers per pair, 150 ms. The stitch shows no visible seams.
- [x] Output: `hdr::write_linear_dng` generalizes the HDR writer (`LinearDng`:
      upright, default crop, software tag). The panorama is a 16-bit linear DNG at
      orientation 1, with the suggested crop as `DefaultCrop`: readers show the crop,
      and the curved edges stay in the file. Written as `<reference>-Pano.dng` and
      added to the library.
- [x] `safelight pano <photos…>`, server `MergePano`, and an Inspector "Panorama"
      button beside "HDR" for 2–30 selected photos. Verified in headless Chrome on a
      throwaway library (2388 × 1253 from three 1200 × 1300 views). Protocol v24.
- Not yet:
      - Multi-band blending (moving subjects ghost in the overlaps).
      - Bundle adjustment.
      - Spherical projection for tall or 360° panoramas.
      - Boundary warp.
      - Real panorama sets to test against (the library has none).
- Next: harden HDR and panorama (Slices O, P); then AI denoise (Q) and People masks (R).

### Slice O: HDR hardening ✅

- [x] **Alignment:** each bracket is registered to the reference with the panorama's
      feature matcher.
      - It produces a full homography (turn, roll, slight perspective), accepted when
        every corner moves less than 10% of the frame; bitmap translation remains
        the fallback.
      - Detector input is normalized to its median brightness, so a ¼× and a 4×
        frame look alike to it.
      - Registration runs at 2000 px with sub-pixel corners (a parabola through the
        Harris response).
      - If the homography is within 0.15 px of a whole-pixel shift at every corner
        (a tripod), that exact shift is used and nothing is resampled. Otherwise
        frames are sampled bilinearly.
- [x] **Ghosts:** where a frame disagrees with a trustworthy reference by more than
      ~0.35–0.7 EV, found on an 8 px grid, then grown and softened (±2 cells each),
      the frame is left out smoothly. This replaces the per-pixel cut that left
      speckle at the edges of moving things.
- [x] **Tests:** synthetic brackets turned ±1.5° and shifted, with a dark subject
      moving through the bright frame, merge within 5% everywhere, keep the texture's
      contrast, and leave the subject out. Translation-only alignment fails the same
      test at 24% error, and no ghost map fails it at 62%.
      - Real-raw probe (half size): shifts exact; 0.26% mid-tone error; 420 ms.
      - The panorama stitcher gets the sub-pixel corners too (inliers per pair
        ~270 → ~450 on its probe).


### Slice P: panorama hardening ✅

- [x] **Two-band blending.**
      - Each frame gets a low-pass copy (two box blurs, ~½% of its long edge).
      - The low band is feathered across overlaps, so exposure and vignetting steps
        fade over a wide seam.
      - The detail on top comes from one frame per pixel, the one weighing most
        there, so moving things and small misalignments never show twice.
      - In the low band, a frame is softly left out where it disagrees with the
        detail frame by more than ~0.3–0.6 EV in any channel. That removed the faint
        smudge a moving subject still left (a red subject at scene brightness was
        invisible to a luminance-only check).
- [x] **Multi-link refinement.** The strongest-link tree places frames, then four
      sweeps refit each frame's homography to every link's inlier matches, mapped
      into the reference through its neighbors. This settles loops in grids instead
      of piling errors on one link.
- [x] **Focal length:** the value that makes all centered pair homographies closest
      to rotations (`K⁻¹HK` vs orthonormal), by a log scan and golden section. The
      closed-form Szeliski–Shum estimates degenerate on pure pitch: a 2 × 2 grid came
      out 12% off. The fit is now within 0.3–0.7% on every probe scenario.
- [x] **Vertical panoramas:** a horizontal-axis cylinder when the sweep is taller than
      wide.
- [x] **Tests:**
      - A procedural 2 × 2 grid with a red subject passing near one frame's edge:
        all frames placed, focal within 3%, no trace of the subject. Without the
        low-band check it leaks (0.094).
      - The focal fit recovers a pure pitch.
      - Real-raw probe (horizontal, moving subject, 2 × 2 grid, vertical): all
        seamless and correctly framed, 0.2–0.35 s each at half size.
- Not yet: full bundle adjustment (rotations + focal by LM), spherical / 360°
  projection, boundary warp.

### Slice Q: AI denoise ✅

- [x] **Model:** SCUNet (Zhang et al. 2023, Apache-2.0 code and weights), the blind
      "real, PSNR" variant, which stays faithful (the GAN variant invents texture).
      ONNX export by Heliosoph: a 3.8 MB graph plus 73 MB of weights.
      `safelight models fetch scunet` downloads it, SHA-256-checked. A permissive
      license and one of the strongest blind real-photo denoisers, so no non-commercial
      alternative was needed.
- [x] **tract:** the export records symbolic shapes inside the graph; loading with
      `with_ignore_value_info` / `with_ignore_output_shapes` and a fixed 256 px input
      works. One tile takes ~1.0 s on one core.
- [x] **`segment::denoise`:**
      - **Encoding:** the model was trained on sRGB, so camera RGB is white-balanced,
        scaled so nothing exceeds 1, and gamma-encoded for it, then decoded back.
      - **Tiles:** 256 px tiles overlap by 32 px with feathered weights, run in
        parallel.
      - **Mean matching:** gamma-domain denoising shifts local means by a few % in
        deep shadows. Each channel is scaled back to the original's local mean
        (radius 24 px, ratio clamped to ±25%); measured bias goes from −1.6…−3.4% to
        ~0.1%.
      - Sensor-clipped pixels stay as they were, and Amount (0–100) blends with the
        original.
      - Tests run with stand-in models: the identity reassembles 3 × 2 tiles exactly;
        a smoothing, darkening model gets its darkening taken back out; amount 0 is
        the original; clipped pixels stay.
- [x] **Output:** `<stem>-Denoised.dng` beside the raw (16-bit linear DNG, the raw's
      camera, color, EXIF and orientation), added to the library.
      - `safelight denoise <photos> --amount N` (default 50).
      - Server `Denoise { ids, amount }`.
      - An Inspector "Enhance → Denoise" button with an Amount slider (raws only).
      - Real photo (your ISO 3200 `IMG_7291`, 18 MP): 75 s on 10 cores. The heavy
        luminance and color noise is gone and fabric weave and edges are kept; the
        output is 70 MB.
- Not yet: a GPU path, denoising on the raw mosaic before demosaic (as Lightroom
  does).

### Slice R: People masks ✅

- [x] **Models** (all permissive, so no CelebAMask-HQ, non-commercial, face parser
      was needed; `safelight models fetch people`, 32 MB, SHA-256-checked):
      - YuNet (MIT, 0.2 MB) finds faces.
      - EasyPortrait SegFormer-B0 at 512 px (weights CC BY-SA 4.0, ONNX conversion
        Apache-2.0) parses each face into skin, brows, eyes, lips and teeth. It is
        the only open face parser with a teeth class.
      - MediaPipe selfie multiclass (Apache-2.0) finds hair, body skin and clothes.
      - All run in tract: faces 21 ms, a face parse 270 ms, body 70 ms.
- [x] **`segment::people`:**
      - Faces: YuNet on a 640 px letterbox (decoding its three strides, then NMS).
      - Face parts: each face is cropped at 1.9× its box, parsed, and pasted back
        (max, feathered at the crop edge).
      - Body parts: MediaPipe on the whole photo plus a 3.2× head-and-shoulders crop
        per face.
      - Eyes split into sclera and iris & pupil by brightness within each face's
        eyes.
      - Person is the non-background plus every part.
      - Edges are snapped with a guided filter: a fine radius for face parts, a wider
        one for hair, body and clothes.
      - Results: a portrait (one face) in 1.5 s; a 12-person group photo in 5.3 s
        with every face, hair, clothes and each smile's teeth.
- [x] `Target` gains Person, FaceSkin, BodySkin, Eyebrows, Sclera, Iris, Lips, Teeth,
      Hair and Clothes.
      - People are detected at 2048 px, and all ten parts are cached from one pass.
      - Mask alpha maps (brush and detected) go from 512 to 1024 px, on the GPU too
        (8 × 1024² `r32float`), so small parts hold up. Golden tests still within
        1 level.
- [x] **Develop:** a "+ People" menu beside Subject and Sky; each mask is named by its
      part. Verified in headless Chrome: Teeth on a portrait is found in 1.3 s, and
      the tint covers just the teeth.
- [x] **Lightroom:** People parts import by `MaskSubCategoryID`, from the table in the
      installed Lightroom plugin: 2 face skin, 3 iris, 4 body skin, 5 hair, 6 lips,
      8 sclera, 9 eyebrows, 11 clothes, 12 teeth, 13 person. Facial hair (7) has no
      counterpart. Landscape sky (`MaskSubType` 0, category 50006) maps to Sky.
      - Real catalog: its 3 teeth-whitening photos now carry over, confined to the
        teeth.
      - The only Lightroom edits left behind in the whole catalog are 3 third-party
        camera profiles.
- Protocol v26.
- Not yet: facial hair, other landscape categories (water, vegetation...). Per-person
  selection came in Slice T.

### Slice S: Work progress ✅

- [x] **`Event::Work(Option<WorkProgress>)`:** what's being done, how far (0–1, or
      unknown), about how long is left, and whether it can be cancelled.
      - Clients that connect mid-job get the current state first.
      - Denoise reports by model tile, at most 4 times a second. The rate is timed
        from the first tile, so decoding the raw doesn't skew it. Later photos are
        estimated from those already done.
      - HDR merges and panoramas report what's running (no fraction).
      - Heavy jobs run one at a time; a second request waits its turn.
- [x] **`Request::CancelWork`:** denoise stops at the next tile and writes nothing for
      that photo; photos already finished are kept ("Cancelled; kept
      B-Denoised.dng."). Denoise progress callbacks return `false` to stop
      (`SegmentError::Cancelled`, `CatalogError::Cancelled`).
- [x] **Inspector:** a progress bar under Enhance/Merge with the label ("Denoising
      A.dng (2 of 2)"), percent, "about 40 s left", and Cancel. The buttons stay
      disabled while any heavy job runs, including one started in another tab.
      - The CLI prints a percentage.
      - Verified in headless Chrome on two raws: the estimate settles within a few
        seconds of each photo starting and tracks to the end. Cancelling during the
        second photo kept the first.
- Protocol v27.

### Slice T: One person's People masks ✅

- [x] **Owners** (`segment::people::Owners`): who each pixel belongs to, on a grid
      of up to 512 px, made in the same pass as the parts.
      - Faces are numbered left to right (at most 250).
      - Each pixel goes to the nearest face, measured along the people's silhouettes.
        Crossing background costs 8×, so people with a gap between stay apart.
      - Sideways steps cost double, since bodies hang below faces. A smaller person
        beside a bigger, nearer one keeps their own body. (Scaling distance by face
        size was tried first; the test showed it let a big face swallow its
        neighbor.)
      - Weights are soft (a tent of 2 cells) at the seams between people.
      - On the 12-person group photo every body follows its face, and seams fall
        between people.
- [x] **Masks:** `MaskShape::Detected` gains `person: Option<[f32; 2]>`: a point on
      the person, in display fractions, like Lightroom's reference point. `None` is
      everyone; masks saved before this read as everyone.
      - `MaskShape::detect()` and `Detect { target, person }` key the detections
        (`DevelopSettings::detections_needed` / `attach_detections`).
      - One person's map is everyone's times that person's weight. It's remembered
        in memory, and `owners` is cached beside the part maps.
      - A cached detection no longer needs the models installed; only detecting
        does.
- [x] **Server:** `/detect/{id}/{target}?person=x,y` and
      `Request::Faces { id, lens }` → `Response::Faces { faces, aspect }`.
- [x] **Develop:** a selected People mask shows round face chips (cropped from the
      unedited photo) under the mask list: All, or one person. The mask list says
      "(one person)".
      - Verified in headless Chrome on the group photo. Teeth for everyone finds 13
        blobs; picking the grandfather leaves only his teeth, and his face skin
        only his face.
- [x] **Lightroom:** People masks import their `ReferencePoint`, converted to the
      displayed photo. Your 3 teeth-whitening photos (portraits) import with a point
      that lands on the teeth Lightroom whitened.
- Protocol v28.

### Slice U: Adobe's profiles and Camera Raw's tone ✅

Found while checking the last Lightroom gap. The 3 "other camera profiles" were
TIFF/JPEG files on "Embedded" (their own colors), which needs nothing. The real gap was
silent: 1,092 photos in the catalog use **Adobe Color**, Lightroom's default since 2018,
and Safelight dropped it.

- [x] **Camera Raw's default tone curve** (`pipeline::acr3`): the 1,025-point "ACR3"
      curve from Adobe's DNG SDK (`dng_tone_curve_acr3_default`, DNG SDK license),
      linear in and out.
      - Camera Raw applies it with any profile that has no `ProfileToneCurve` of its
        own; none of the 1,505 installed Adobe Standard DCPs nor the library's DNGs
        has one. `Profile::tone_curve` reads the tag when there is one.
      - With the camera profile it replaces Safelight's base contrast in the tone
        LUT. The Contrast slider still works on top.
- [x] **Profile looks** (`pipeline::look`, `catalog::looks`): Adobe Raw's Adobe
      Color, Portrait, Landscape, Neutral, Vivid and Monochrome, plus the B&W and
      Modern profiles built the same way.
      - Each is Adobe Standard plus a look table (36 × 16 × 16, in Camera Raw's
        base-85 + zlib "big table" text), a tone curve and hidden offsets (Clarity,
        Highlights/Shadows, black and white).
      - Read from Adobe's installed XMPs (or `SAFELIGHT_LOOK_DIR`); Safelight
        doesn't ship them.
      - Creative profiles with 3D RGB tables and the Adaptive (AI) profiles aren't
        supported and aren't offered.
      - `DevelopSettings.look: Option<LookRef>` (by name). The look is attached
        before rendering, like detections. It travels with the presence group.
      - The look's table runs after the profile's own look table, on the GPU too (a
        second table slot, uniforms 80 vec4). Its curve goes in before the edit's
        curves; its offsets are added to the sliders.
- [x] **Server/browser:** `/look/{name}` (postcard) and `DevelopInfo.looks`
      (group, name). The Profile menu lists them grouped as Adobe files them.
      `/profile/{id}` is versioned by protocol.
- [x] **Lightroom:** `Look.Name` imports when it's a look-table profile on Adobe
      Standard; "Embedded" profiles no longer count as a gap.
      - Real catalog: 783 photos import edits (was 237: 546 had Adobe Color as their
        only edit). **Nothing in the catalog is reported as not carried over.**
- [x] **Against Lightroom's own renders** (the previews it embeds in DNGs it
      updated; `look_check` example; 24 photos spread over the library):

      | Rendering | Mean ΔE | Lightness |
      |---|---|---|
      | Safelight profile (before) | 11.31 | darker |
      | Adobe Standard + ACR3 curve | 7.45 | +3.6 |
      | + Adobe Color | **6.85** | +2.8 |

      - Photos without tone edits land at ΔE 3.3–5 (L +1 to +2).
      - Three outliers (ΔE 15–19, L +10 to +13) all have Exposure/Shadows edits.
        Their previews are older than the edits: rendered with the tone sliders
        scaled to 0, they match best (L +0.5 and +0.9 for two of them; `SWEEP` in
        `look_check`).
- [x] Golden tests: a synthetic look on the synthetic profile; all 11 sample raws
      within 1 level for every camera-profile case. Headless Chrome: each look
      renders distinctly on the GPU (Monochrome exactly neutral).
- Protocol v29.
- *(Creative profiles and the Amount slider: Slice Y; adaptive profiles: Slice Z.)*

### Slice V: crop-aware zoom, histogram and a straighten ruler ✅

The Stage 5 crop leftovers.

- [x] **100% zoom follows the crop.** The zoom center is in the crop's rotated
      frame and stays inside the crop (a crop smaller than the view is centered).
      - The tile fetched is the upright photo region covering the turned viewport.
        It's shown rotated by the straighten angle (CSS, about the photo's center)
        inside a box clipped to the crop. The GPU tile and the server-JPEG fallback
        share the placement.
      - Clicking the fitted view zooms on the clicked point in the frame; Z zooms
        into the crop's middle.
      - Verified in headless Chrome: no blank corners at −4°; panning stops flush
        at the crop's edge.
      - At an angle the 1:1 pixels are resampled by the browser's rotation.
- [x] **The histogram counts only what the crop keeps.** `Crop::keeps` tests a
      pixel; `RenderPlan.crop` reaches the GPU (2 uniform vec4s, 82 in all) and the
      compute pass skips pixels outside.
      - Develop renders stay uncropped (the crop is placement), so the plan's crop
        is only for the histogram.
      - The server-image fallback samples the same way.
      - A new crop redraws on the GPU (cheap) to refresh it.
      - Golden: a cropped and straightened case. The GPU histogram equals the CPU
        one restricted by `keeps`.
- [x] **Straighten ruler:** in the crop tool, drag outside the crop box (or anywhere
      with Alt) to draw a line. On release the photo turns so the line is level, or
      plumb if it's nearer vertical. Lines have no direction, and the angle adds to
      the current one, within ±45°.
      - Verified in headless Chrome: a line drawn 4° off level sets −4.0°.

### Slice W: lens profiles: coverage, chromatic aberration, sensor sizes ✅

- [x] **Element-spelled profiles.** 587 of Adobe's 3,656 `.lcp` files write fields as
      elements (`<stCamera:FocalLength>50</…>`), and the reader only knew attributes.
      Leaf elements are now rewritten as attributes in place, in the parser and the
      lens-name index, and each model is read from its own section.
      - Your Canon EF 50mm f/1.8 II, used for 466 photos, is one of them; lens
        corrections were unavailable for all of them.
- [x] **Lateral chromatic aberration** from the profile (899 profiles carry it):
      red's and blue's models relative to green (`ScaleFactor` and three radial
      terms, each with its own center and focal), interpolated across focal lengths
      like distortion.
      - Applied with the lens correction, each channel resampled at its own source.
      - Test: on a soft-edged disc with ±2% channel scaling, the fringes drop below
        a quarter.
- [x] **Profiles measured on another sensor size.** A profile measured on a
      full-frame camera (`SensorFormatFactor` ≈ 1) treated an APS-C photo's corner
      as the full frame's corner, over-lifting it close to white.
      - The model is now rescaled about the center by the ratio of crop factors.
      - The photo's crop factor comes from its EXIF focal-plane resolution
        (`safelight_decode::crop_factor`): the T5i reads 1.59.
      - Files without it (Canon CR3) keep the profile's scale; your R5/R6 are full
        frame like their RF lens profiles.
      - On a T5i + 50mm photo at f/3.2, the corner lifts about ⅓ stop instead of
        blowing out.
- [x] `lens::VERSION` is in the corrected-proxy cache key, so cached corrected proxies
      are remade.
- Not yet: amount sliders, manual corrections. *(lensfun: Slice X.)*

### Slice X: lensfun for lenses Adobe lacks ✅

- [x] **lensfun's database** (CC BY-SA 3.0; not shipped) is read when no Adobe
      profile matches: `safelight models fetch lensfun` downloads it into the models
      folder, or a system install (`/opt/homebrew`, `/usr`, lensfun's own updates
      folder) or `SAFELIGHT_LENSFUN_DIR` is used.
- [x] Lenses match by EXIF name with or without the maker (`EF24mm f/2.8` →
      "Canon EF 24mm f/2.8"); among mount variants the fullest calibration wins.
- [x] Calibrations convert to Adobe's model, so interpolation, sensor-size scaling
      and the renderer are shared:
      - Distortion (`ptlens`, `poly3`, `poly5`) and TCA (`linear`, `poly3`) are in
        Hugin's units (r = 1 at half the short side). `ptlens` needs odd powers, so
        `Radial` gained r and r³ terms.
      - `pa` vignetting has r = 1 at the corner.
      - lensfun models are centered and sized by the frame's diagonal
        (`LensModel::centered`).
      - Fisheye and other non-rectilinear lenses get vignetting and TCA only.
- [x] Tests: the parse and EXIF-name match; vignetting lifts the corner by exactly
      1 / (1 + k1 + k2 + k3) on the calibration frame and less on APS-C; a line bent
      by an exaggerated `ptlens` comes out straight to within a pixel.
- [x] Your EF 24mm f/2.8 (260 photos) is corrected from lensfun's 5D calibration:
      about 2% barrel, and at f/2.8 a full-frame corner 2¼ stops dark (on the T5i
      the corner is nearer the middle and lifted much less).
- `lens::VERSION` is 3.

### Slice Y: creative profiles and the profile Amount ✅

- [x] **3D RGB tables** (`crs:RGBTable`: the DNG SDK's `dng_rgb_table` stream in the
      big-table text encoding: per entry three u16 offsets from the identity, then
      primaries, encoding, gamut handling and min/max amount). 1D tables become 3D.
      - Applied after the tone curve (as the DNG 1.7.1 spec places `RGBTables`), on
        the display-encoded output: to the table's primaries (sRGB, Adobe RGB,
        ProPhoto, P3, Rec. 2020) and encoding (linear, sRGB, 1.8, 2.2, Rec. 2020),
        clipped (keeping the excess with gamut extension), trilinear lookup, back.
      - Blended by `RGBTableAmount` × the look's Amount, up to the table's maximum.
- [x] **sRGB-encoded look tables** (version 2 look tables; `ProfileLookTableEncoding`
      in DCPs): the value axis and scale are sRGB-encoded. Every B&W look uses them,
      so none of the B&W looks had been rendering (they failed to read).
- [x] **A look's own settings** are read like a preset (contrast, blacks, the
      color mixer, color grading, parametric and per-channel curves...), not just
      clarity/highlights/shadows. Its sliders add to the edit's; its curves go
      before the edit's (`apply_curves3`), its grading applies unless the edit has
      its own.
- [x] **Amount** (`LookRef::amount`, 0–200%): scales the look table's shifts, the
      curves' bend, the slider offsets and the RGB table's blend. A slider under the
      profile menu; Lightroom's `Look.Amount` is imported.
- [x] Offered: Adobe Raw, Artistic, B&W, Modern, Vintage (56 looks). Camera-matching
      looks restricted to other cameras aren't. Adaptive profiles still aren't.
- [x] Tests: identity tables in every primaries/encoding change nothing; an inverting
      table inverts by its amount; every installed creative profile reads; GPU golden
      case "creative look at 140%" (sRGB look table, per-channel curves, Adobe RGB
      gamma 2.2 table) matches the CPU.
- Protocol 30 (`LookRef.amount`, `HsvTable.srgb`, `Look.settings`).

### Slice Z: adaptive profiles ✅

Adobe's Adaptive Color / Adaptive B&W are made per photo by an AI model (their XMP
holds only a look table; `ProfileGainTableMap` and `RGBTables` are generated). Safelight
can't run that model, so its adaptive profiles are its own, under the same names (so
Lightroom edits that use them carry over):

- [x] **Per-photo tone** (`AdaptiveTone`: exposure, highlights, shadows, whites,
      blacks): auto tone on the camera profile at the as-shot white balance from
      neutral sliders, shadows/whites/blacks at 80% (it sits under the edit). Added
      under the edit's sliders, scaled by the Amount; local (process version 2).
- [x] Attached per photo like detections: the catalog makes it from a half-size
      decode (~0.5 s) and caches it (`{hash}-adaptive-auto1-v1.json`); the server
      serves it at `/adaptive/{id}` for the GPU path.
- [x] Adobe's look table from their Adaptive XMP when installed; B&W is grayscale.
- [x] Offered in the profile menu ("Adaptive" group) whether or not Adobe's files are
      installed. Lightroom's Adaptive Color / B&W import as these (with Amount).
- [x] Tests: tone added by amount (and only for adaptive looks); a dark scene gets
      more than a stop; the looks are built in.
- Not yet: a DNG's own `ProfileGainTableMap` (none in your library); semantic
      (subject/sky) color tables like Adobe's.
- Protocol 31 (`Look.adaptive`).

## Stage 7: beyond the browser

### Slice AA: MCP server ✅

- [x] `safelight mcp`: a Model Context Protocol server on stdin/stdout
      (newline-delimited JSON-RPC 2.0), working on the catalog directly. Add it to an
      assistant as a stdio server, e.g. `claude mcp add safelight -- safelight mcp`
      (with `--catalog PATH` for another library).
- [x] Tools: `search_photos` (text, rating, flag, label, camera, lens, folder,
      keyword, collection, dates, sort, paging), `get_photo`, `view_photo` (the
      edited photo as a JPEG image), `set_rating`, `set_flag`, `set_color_label`,
      `set_caption`, `tag_photos`, `list_keywords`, `list_collections`,
      `collect_photos`, `list_folders`, `library_stats`, `get_develop`,
      `set_develop` (a partial edit merged into each photo's), `auto_adjust`,
      `list_profiles`, `export_photos`. Read-only tools carry `readOnlyHint`.
- [x] Edits are recorded in history ("Assistant: …") and previews remade. Bad input
      is a tool error the assistant can read, not a protocol error.
- [x] Tests: a session over a real catalog (initialize, tools/list, search, rate,
      tag, collect, edit, view, errors); base64; edit merging. Checked over stdio on
      the bench library.
- *(Live push of the assistant's edits to open browsers: Slice AI.)*

### Slice AB: installable web app (PWA) and phone layout ✅

- [x] Web app manifest (standalone, Safelight's colors) and icons (192, 512,
      maskable, Apple touch, SVG favicon); iOS standalone meta tags, safe-area insets.
- [x] Service worker (`sw.js`): caches only the app itself. Trunk's hashed builds are
      served cache-first; the page and unhashed files (the proxy worker) network-first
      with the cache as fallback; photos, previews, renders and the API always come
      from the server. It registers only in a secure context: HTTPS, or localhost.
      (An iPhone can still add the page to its home screen over plain HTTP.)
- [x] Opened with no server (offline, or the server restarting): "Can't reach the
      Safelight server right now. Trying again…" and it retries every 3 s, instead of
      an error dump.
- [x] Narrow screens (≤ 900 px): the library sidebar and the photo info slide over
      the photos (☰ and ⓘ in the toolbar; a tap outside or picking something closes
      them). Phones (≤ 600 px): the grid fills the width with at least two columns,
      Develop puts the photo above its panel, controls get taller, taps don't wait
      for double-tap zoom.
- [x] Checked in headless Chrome as an iPhone (390 × 844, touch): no sideways
      scrolling, both drawers, Develop, the service worker active and caching the
      build, and the offline start.

### Slice AC: desktop app (Tauri) ✅

- [x] `crates/safelight-desktop` (Tauri 2): the server runs inside the app on a free
      port of 127.0.0.1, and the web app opens in a native window. Not in the
      workspace's default members (it pulls in a webview toolkit); build it with
      `cargo tauri build` in that crate (`cargo install tauri-cli --version ^2`), or
      run it from source with `cargo run -p safelight-desktop`.
- [x] **No password on your own computer:** the app makes a secret at each launch and
      opens `/auth/local?token=…`, which signs the window in as the library's first
      account. Only with that secret, and only from this machine (not through a
      proxy); the plain server has no such sign-in (`ServerConfig.local_token`).
      With no account yet, it opens account creation.
- [x] The library is `$SAFELIGHT_CATALOG` or the CLI's default. The web app is
      bundled (`Resources/web`; `trunk build` runs before bundling). Exports save to
      Downloads without overwriting. Icons from the PWA's.
- [x] Server: `serve_on(config, listener, stop)` serves on a listener already bound.
- [x] Tests: the desktop sign-in (right secret from this machine → the first
      account; a wrong or missing secret, a proxied request, or a server without a
      secret → 403, no cookie); download names; secrets. Checked: `Safelight.app`
      (48 MB) starts its server, serves its bundled web app, and its window signs
      in and connects.
- Not yet: code signing and notarization (macOS warns on first open), auto-update,
      Windows/Linux builds (configured, not tried).

### Slice AD: a permanent install ✅

- [x] **The web app is built into the server** (`build.rs` sets `cfg(embedded_web)`
      when `crates/safelight-web/dist` exists; `include_dir`). Files are served with
      their types; Trunk's hashed files as immutable, the rest `no-cache`; any other
      path gets the page. `--web-dir` still wins. So `cargo install --path
      crates/safelight-cli` gives one self-contained `safelight`.
- [x] **`safelight service install | uninstall | status`:** a launchd agent on macOS
      (`~/Library/LaunchAgents/app.safelight.server.plist`, started at login and
      kept alive, log in `~/Library/Logs/Safelight/server.log`), a systemd user
      service on Linux. It serves the catalog given (or the default) on `--addr`.
- [x] Set up here: `safelight` installed in `~/.cargo/bin`; the library (catalog,
      previews, proxies) and models moved from `/tmp` to
      `~/Library/Application Support/Safelight`; the service installed on
      127.0.0.1:7420 (behind `tailscale serve` on :8443); the MCP server registered
      as `safelight mcp` on the default library.
- [x] Tests: the launchd agent and systemd unit (arguments, escaping, keep-alive);
      the built-in web app served (page, app routes, manifest type, caching).

### Slice AE: excluded folders and folder watching ✅

- [x] **Excluded folders** (`excluded_folders` table, migration 7): scans and
      imports skip them and everything below; excluding one forgets the photos that
      only live there (a photo with a copy elsewhere keeps it). Files are never
      touched; including the folder again and rescanning brings them back, without
      their edits.
      - Sidebar: ⊘ on a folder (hover; on touch, the open folder) asks first, saying
        how many photos would go and how many have edits. An "Excluded" section
        lists them, each with Include (which rescans).
      - CLI: `safelight exclude PATH [--yes]` (without `--yes` it only says what
        would go), `safelight include PATH`, `safelight excluded`.
      - Paths are canonicalized like roots (`/var` → `/private/var` on macOS).
- [x] **Folder watching** (`notify`: FSEvents, inotify, ReadDirectoryChangesW): the
      server watches every available root; changes in a root rescan it after 3 s of
      quiet (at most 30 s after the first change), one scan at a time. Hidden files
      (below the root), excluded folders and Safelight's own files are ignored. The
      watched roots are refreshed every minute. `serve --no-watch` turns it off.
      Network shares may not report changes; Rescan still works there.
- [x] Tests: exclusion (impact, forgetting, copies elsewhere kept, rescans skip,
      include brings back); the watcher's filters; end to end, a photo copied into
      a watched library appears in the catalog by itself.
- Protocol 32 (`ExclusionImpact`, `ExcludeFolder`, `IncludeFolder`,
      `Sidebar.excluded`).

### Slice AF: HEIC and AVIF ✅

- [x] Decoded by a converter already on the system instead of linking C libraries:
      macOS's `sips` (always present), libheif's `heif-dec` / `heif-convert`, or
      `ffmpeg`, the first that works (`safelight_decode::heif`). `.avif` files are
      cataloged as HEIF too.
- [x] `safelight_decode::load_bitmap` reads any rendered file, sniffing HEIF by its
      `ftyp` brand; previews, export, detection and the server's develop scenes go
      through it.
- [x] HEIF applies its rotation when decoding, so decoded images are upright and
      their orientation is recorded as 1 (never rotated twice).
- [x] Tests: brand sniffing (HEIC, AVIF, compatible brands; not MP4 or JPEG); a
      system HEIC decodes; scanning a HEIC catalogs it with its size, previews it
      and exports it.

### Slice AG: videos ✅

- [x] `MediaKind::Video` (MOV, MP4, M4V, MTS/M2TS, AVI, 3GP, MKV, WebM). Cataloged,
      not edited.
- [x] **Metadata from `ffprobe`:** the displayed size (with the rotation applied),
      length (`duration`, migration 8), capture time (the phone's local time and
      offset from `com.apple.quicktime.creationdate`, else UTC), make/model, GPS
      (ISO 6709).
- [x] **Poster frame** from `ffmpeg` (about a second in, upright, at most 2048 px),
      or on macOS without ffmpeg, Quick Look's thumbnail. Tools are also looked
      for in Homebrew's folders, since a login service gets a minimal `PATH`.
- [x] Videos are hashed from disk (memory-mapped), never read into memory whole.
- [x] **Playback:** `GET /video/{id}` streams the file with range requests (signed in
      only); the loupe shows a `<video>` with the poster. The grid shows ▶ and the
      length; Develop says videos aren't edited; export gives the original file
      (with its own type). The service worker leaves `/video` alone.
- [x] Tests: ffprobe parsing (rotation, local time and offset, GPS, UTC-only); a real
      rotated clip probed upright with a poster; scanning catalogs a clip with its
      length and poster and exports it unchanged; streaming (401 signed out, 206 for
      a range, `video/mp4`, 404 for a photo). Checked in Chrome: the badge, the clip
      loading upright in the loupe, Develop's message.
- [x] Importing from a card copies a video file to file (memory-mapped hash, copy,
      verify), never holding it in memory; test with a clip imported byte for byte.
- Not yet: transcoding (Chrome can't play HEVC), trimming.
- Protocol 33 (`MediaKind::Video`, `GridItem.duration`, `PhotoMetadata.duration`).

### Slice AH: smart collections ✅

- [x] A smart collection is a saved search (`collections.query`, JSON `PhotoFilter`
      without paging): it always shows whatever matches, new photos included, and
      its count is live. Filtering by it ANDs its search into the query, so it
      combines with other filters; one may refer to another (four deep; a cycle
      matches nothing). Photos can't be added to it by hand.
- [x] Web: "Save view…" in the toolbar saves where you are (folder, keyword,
      collection), the search and the rating filter, under a name you give
      ("Smart/…" suggested; `/` makes groups), then opens it. Smart collections
      show ⚙ in the sidebar. Any collection can be deleted from the sidebar (✕ on
      hover, after asking; photos stay).
- [x] MCP: `save_smart_collection` (search_photos' filters plus a path).
- [x] Tests: following the library as ratings change; combined filters; no manual
      adds; nesting and cycles; the MCP tool.
- Protocol 34 (`SaveSmartCollection`, `DeleteCollection`).

### Slice AI: other programs' edits, live ✅

- [x] The server notices writes by other programs (the MCP server, the CLI, a second
      server) through SQLite's `data_version`, checked every 1.5 s: photos changed
      since the last look (`photos.updated_at`, now indexed; preview rebuilds bump
      it too) go to clients as `PhotosChanged`, and a changed library structure
      (photos, keywords, collections, folders, exclusions, missing files) as
      `LibraryChanged`, unless this server just announced one itself.
- [x] Clients already patch grid items and reload the inspector for these, so an
      assistant's ratings, flags, keywords and edits show up in an open browser
      within a couple of seconds.
- [x] Test: another connection rates and tags a photo; a signed-in client gets the
      rating and the library change.
- [x] An open Develop view takes an edit changed elsewhere (another device, the
      assistant) unless it has unsaved changes of its own; undoable. Checked in
      Chrome: an MCP `set_develop` moved the open photo's Exposure to +1.25 live.

### Slice AJ: XMP sidecars ✅

- [x] **Read** when a photo is first cataloged: `name.xmp` beside it (either case, or
      darktable's `name.ext.xmp`): rating (where the file had none), color label,
      keywords (Lightroom's hierarchical ones as paths; flat ones not covered by
      them), title, caption, and Camera Raw / Lightroom develop settings (mapped like
      presets, recorded in history as "From XMP sidecar").
- [x] **Write** (`Catalog::write_sidecar`): rating, label, keywords (`dc:subject` and
      `lr:hierarchicalSubject`), title and caption go in; anything else in an
      existing sidecar (Lightroom's develop settings) is kept; namespaces are added
      as needed; rewriting is idempotent and atomic. Safelight's own edits aren't
      written. `safelight write-xmp [targets]` writes them on demand;
      `safelight serve --write-xmp` writes them as photos change.
- Lightroom keeps a DNG's metadata inside the DNG and ignores sidecars for it.
- [x] Tests: a Lightroom sidecar read (rating, label, keywords, title, develop);
      writing keeps develop settings, removes a cleared label, escapes text, is
      idempotent, and works from nothing; scanning takes a sidecar in, and writing
      after a change updates it.

### Slice AK: devices and view-only accounts ✅

- [x] **Devices:** "Devices" in the status bar lists where this account is signed in
      (browser and system from the user agent, last seen, "this device"), with Sign
      out per device and "Sign out all other devices". Sessions are named by the
      first 8 bytes of their hash, never their secret; signed-out ones leave the
      server's cache at once, so their connections end on the next request.
- [x] **View-only accounts** (`users.role`, migration 10): `safelight user add NAME
      --viewer`, `safelight user role NAME viewer|editor`; `user ls` shows roles.
      The server refuses anything but looking (grid, photo, sidebar, develop
      settings, history, presets) and managing one's own devices
      (`Request::allowed_to_viewers`); photos, previews, renders and downloads
      still work. The web app learns it from the handshake (`Welcome.can_edit`),
      shows "View only", ignores rating/flag/label keys and doesn't open Develop.
- [x] Test: a viewer can list photos but rating is refused; an account with two
      devices lists both, signs the other out, and that one can no longer connect.
- Protocol 35.

### Slice AL: paged grid ✅

- [x] The web app loads the grid 10,000 photos at a time: the first page shows at
      once, the rest are appended (focus follows the photo you were on when it
      arrives; the selection keeps only what's still shown).
- [x] Every sort ends with the photo id, so pages never overlap or skip on ties.
- [x] Measured on a synthetic 120,285-photo library: a first page in 0.11 s, the
      middle and last pages in 0.17 s (the whole list in 0.21 s server-side; the
      win is not sending and decoding megabytes before showing anything).
- [x] Test: pages put together equal the whole query for every sort, with ties.

### Slice AM: compare, survey, drag and drop ✅

- [x] **Compare (C, ◫):** the focused photo beside a candidate, both at loupe size;
      the arrows step the candidate through the selection (two or more selected) or
      the shoot; clicking the candidate makes it the active one (they swap).
- [x] **Survey (N, ⊞):** the selection tiled to fit; click a tile to make it active, ✕
      on a tile drops it from the selection; the arrows move among them.
- [x] In both, flags, ratings and labels go to the active photo only, not the whole
      selection (as in Lightroom).
- [x] **Drag and drop:** drag a photo (or the selection, if it's part of it) from the
      grid onto a manual collection to add it, or onto a keyword to tag it; the
      target highlights while dragging over.
- [x] Checked in Chrome: Compare shows two with one active; Survey tiles a 4-photo
      selection; P in Survey flags one photo; a drag carries the selection's ids.
- Later: synchronized zoom in Compare.

### Slice AN: landscape masks ✅

- [x] Water, Vegetation, Mountains, Architecture, Natural ground and Artificial
      ground (Lightroom's Landscape categories beyond Sky): `segment::landscape`,
      one pass of SegFormer-B0 trained on ADE20K (150 scene classes; NVIDIA's
      weights, non-commercial license; 15 MB, `safelight models fetch landscape`).
      Each category sums its classes' softmax (water, sea, river, lake, waterfall,
      pool; tree, grass, plant, flower, palm; mountain, hill, rock; building, house,
      skyscraper, tower, hut, bridge, wall; earth, field, sand, land, dirt track;
      road, sidewalk, floor, path, runway), is upsampled and refined against the
      photo's edges with the guided filter. All six are made and cached together
      (`landscape1`); ~0.35 s for the first, the rest from cache.
- [x] Masks panel: "+ Landscape" beside "+ People". Lightroom's Landscape masks import
      by category ID (50001 architecture, 50002 mountains, 50003/50004
      artificial/natural ground, 50005 vegetation, 50007 water; no snow).
- [x] Tests: every category has classes; with the model, a synthetic lakeside gets
      water at the bottom and vegetation in the middle. Checked on your garden group
      photo: sky, trees and lawns, the patio as artificial ground, the brick pillars
      and arbor as architecture.
- Sky stays the network-free detector.
- Protocol 36 (new `Target`s).

## Stage 8: other computers

A computer elsewhere (a Mac or Windows PC with the camera cards, a laptop on a trip)
runs `safelight agent`, which dials out to the server over Tailscale. Order decided
2026-12-24: importing through it first, then indexing photos where they are.

### Slice AO: pairing, presence and browsing ✅

- [x] **Pairing:** `safelight agent pair <server>` opens `/agent/pair` and shows a code
      (8 characters, no look-alikes, good for 10 minutes, kept only in memory). Someone
      signed in enters it under Devices → Add a computer (`PairAgent`, editors only;
      wrong codes are rate-limited); the computer is stored (`agents`, migration 11,
      token hashed like sessions, acting as the account that paired it) and gets its
      token over the same socket. Settings live in the agent's `agent.json`, readable
      only by its user.
- [x] **Presence:** `safelight agent run` keeps `/agent/ws` open (Bearer token),
      introduces itself (version, platform, shared folders), answers pings, and
      reconnects with backoff up to a minute. The server pings every 20 s, drops an
      agent silent for a minute, and replaces an older connection from the same
      agent. A different agent protocol is refused with a message saying to install
      the same release on both. `AgentsChanged` keeps every open app current.
- [x] **What a computer exposes:** removable volumes (on Windows, every drive but the
      system one) and folders shared with `safelight agent share` — never the rest of
      the disk; `..` and symlinks are resolved before checking. Folder browsing moved
      to `safelight_catalog::browse` so the server and agents share it.
- [x] **App:** Devices lists computers (connected, or when last seen; platform; Remove)
      and pairs new ones; the Import dialog's "From" picks this server or a connected
      computer and browses it.
- [x] **Background:** `safelight service install --agent` (launchd `app.safelight.agent`,
      systemd `safelight-agent.service`; on Windows a per-user logon entry running it
      without a console window, logging to `%LOCALAPPDATA%\Safelight\agent.log`).
- [x] **Windows:** the CLI and agent cross-compile for `x86_64-pc-windows-gnu` (TLS via
      rustls + ring, which needs no cmake/nasm). Not yet run on a real Windows PC.
- [x] Test: an agent pairs by a loosely typed code (a wrong one is refused, a code
      works once), comes online with its shared folder, is browsed through the server
      (outside the shared folder is refused, `..` included), and once removed is hung
      up on and refused on reconnect.
- Protocol 37 (agent requests, `Browse.agent`); agent protocol 1.

### Slice AP: importing from a computer ✅

- [x] **Survey:** the agent hashes the chosen folder and reads when each photo was
      taken (`safelight_catalog::survey`, the same rules as a card import; links that
      lead outside what's shared are refused per file), reporting progress
      ("Checking photos on Studio PC: 120 of 900"). Preview and the Import that
      follows share one survey (kept 15 minutes), so a card is read once.
- [x] **Plan:** the server compares against `files` and `import_sources`
      (`Catalog::plan_remote`): only photos the library doesn't have travel, a folder's
      copies once; Preview shows where they'll land.
- [x] **Transfer:** on its own socket (`/agent/upload`, the agent's token, one per
      import), 1 MB chunks into a hidden staging folder beside the catalog
      (`.catalog.staging/agent-<id>-<folder>`). Each file is checked against the hash
      from the survey before it counts; a partial file is resumed from where it
      stopped, also across server restarts; a dropped connection is waited out (10
      minutes per drop, 20 drops) and the rest asked for again. Calls in flight end
      with the agent's connection, and a newer upload connection supersedes an older
      one, so two never write one file. Progress by bytes, with time left, and
      Cancel.
- [x] **Import:** the usual one, on the staged files (date folders from the capture
      date or the original file date, DNG conversion, verified copies, sources
      remembered); staging is removed after.
- [x] Tests: survey and plan (library copy and in-folder duplicate skipped, raws
      planned as DNGs, unpermitted files refused); end to end, a computer's folder
      imports only what's missing, a 3 MB file resumes from a half-arrived part and
      lands intact, a second Preview finds nothing new, and a corrupted partial upload
      is refused rather than imported. Checked in the browser: Preview then Import of
      three photos from a paired computer.
- Protocol 38 (`Import.agent`); agent protocol 2.

### Slice AQ: uploading from a phone ✅

- [x] **This device (upload)** in the Import dialog's "From": pick photos and videos
      (the picker offers originals: HEIC, DNG and raws as well as images and videos).
      The page hashes each file a 4 MB slice at a time (BLAKE3 in wasm, so a long
      video never sits in memory) and asks the server which it lacks (`PlanUpload`);
      not-a-photo files are skipped and counted.
- [x] Wanted files go up as `PUT /upload/{job}/{index}?offset=N`, 8 MB per request,
      signed in as the account (same-origin only, editors only). The server answers
      with the bytes it holds, so a request lost on a flaky phone connection is
      retried from where the server got to (a stale offset gets 409 and the right
      one); each file is checked against its hash before it counts (422 if not).
      `FinishUpload` imports what arrived exactly as a card import would;
      `CancelUpload`/Stop drops it; unfinished uploads are discarded after a day.
- [x] Shared with computer imports: the staging folder, store-and-verify, progress
      (everyone sees "Receiving photos from matt"), and the import step.
- [x] Test: from four chosen files (one the library has, one not a photo, one sent
      in two chunks with a stale resend in between, one damaged on the way) exactly
      the good new one is imported, whole; unauthenticated and unwanted PUTs are
      refused. Checked at phone width in Chrome: choose, plan ("2 new · 1 already
      · 1 skipped"), upload, import.
- Not yet checked on a real iPhone: whether Safari hands over HEIC originals or
  converts them to JPEG.
- Protocol 39.

### Slice AR: joining with a Tailscale auth key ✅

- [x] `safelight agent pair <server> --tailscale-key tskey-auth-…` (or `TS_AUTHKEY`):
      the agent joins the tailnet with a node of its own, embedded with Tailscale's
      experimental pure-Rust `tailscale` crate (0.8, feature `tailnet`, on by default).
      No Tailscale app on that computer, and only the agent's traffic uses the node.
      The node's keys live beside `agent.json` (`tailnet-keys.json`), so the auth key
      is needed once; re-pairing without a key keeps the node.
- [x] The server is found by its tailnet name (`peer_by_name` on the `…ts.net` host;
      embedded nodes have no MagicDNS), the TCP connection is made over the tailnet and
      TLS (Tailscale Serve's certificate) and the WebSocket ride on top. All agent
      connections now go through one path (`connect::open`), direct or tailnet.
- [x] Limiting it to the Safelight server is the tailnet policy's job: a tagged key
      and a grant from the tag to the server's port (README).
- [x] Builds for macOS and Windows (a full `safelight.exe` links with mingw).
      Checked: direct HTTPS to the live server through Tailscale Serve (pairing code
      issued). **Not yet checked:** joining with a real auth key (needs one from your
      tailnet), and anything on a real Windows PC.

### Slice AS: folders kept on another computer ✅

- [x] **Add without copying** (Import dialog, From a computer): the folder joins the
      library where it is (`AddAgentFolder`). Its root is recorded as
      `agent:<id>:<path there>` (no schema change, never mistaken for a local path);
      `RootInfo.agent` says which computer.
- [x] **The scanner takes a file source** (`FileSource`: list, read): `LocalFiles` for
      this computer's disks, `AgentFiles` in the server for a computer's, so moves,
      duplicates, changes, missing files and sidecars reconcile exactly as for local
      folders. The agent lists the folder and reads files 8 at a time in parallel
      (`ListRoot`, `ReadFiles`: hash, and unless unchanged, metadata, previews at the
      server's sizes, the XMP sidecar); previews are made there, so only small JPEGs
      travel. Links that lead outside what's shared are refused per file.
- [x] Scanned when added, on Rescan, and whenever the computer connects (catching up
      on what changed while it was away). A computer that's away is skipped, its
      photos stay browsable and are never marked missing for it.
- [x] App: the sidebar names such folders "Pictures on Studio PC", files show which
      computer they're on, and they're neither import destinations nor excludable
      (yet). CLI `scan` leaves them to the server; `roots` marks them.
- [x] Tests: scanning a folder through another source (sidecar rating taken in,
      unchanged files not re-read, a deleted one goes missing, nested roots refused
      per computer); end to end, an unshared folder is refused, a shared one is
      cataloged with previews served here, it's in the sidebar but not among import
      destinations, and a photo added there arrives on Rescan. Checked in the browser.
- Protocol 40, agent protocol 3.
- Next: Develop, export and merges for these photos need the original (fetched on
  demand), and edits' previews are re-rendered from it.

### Slice AT: originals on demand ✅

- [x] Everything that needs a photo's pixels (Develop's scenes and editing proxy,
      export, detection for masks, HDR/panorama/denoise sources, previews re-rendered
      after an edit, video playback) asks the catalog for `original(id)`: a copy on
      this server if there is one, else the file fetched from the computer it's kept
      on. The server registers the fetcher for its catalog
      (`safelight_catalog::originals::register`).
- [x] A fetch is an upload from the agent like an import's (resumable, checked against
      the file's hash) into `catalog.originals/`, named by hash, least recently used
      out first past 20 GB. One fetch at a time; progress shows as "Fetching IMG_1.CR3
      from Studio PC". No catalog reads while a fetch waits (the caller holds a
      connection), so fetches can't starve each other.
- [x] With the computer away: browsing and organizing work; Develop works for photos
      opened before (their originals and editing proxies are cached); anything else
      says the file is kept on a computer that isn't connected. XMP sidecars aren't
      written beside files kept elsewhere (yet).
- [x] Test: a kept photo exports and builds its editing proxy (fetched once, cached);
      after the computer disconnects it still exports, while an unfetched one fails
      saying the computer isn't connected.

### Slice AU: watching kept folders ✅

- [x] When a computer connects (and when a folder is added), the server tells it which
      of its folders are kept in the library (`Watch`); the agent watches them (notify:
      FSEvents, inotify, ReadDirectoryChangesW) and says `Changed` once a folder has
      been quiet 3 s (or 30 s into a long copy), ignoring hidden files. The server
      rescans just that folder, waiting its turn if a scan or import is running.
      While disconnected nothing is watched; the catch-up scan on connecting covers it.
- [x] Test: a photo dropped into a kept folder is cataloged without a Rescan.
- Agent protocol 4.

### Slice AV: leaving out folders on another computer ✅

- [x] "⊘" (and Include) work on kept folders too. The exclusion is recorded like any
      other (`agent:<id>:<path>/cache`); the server sends each root's exclusions,
      relative to it, with `ListRoot` and `Watch` (`KeptRoot`), so the agent neither
      walks nor watches them. Changing one while the computer is connected updates
      what it watches. Adding an excluded folder again brings it back.
- [x] Tests: exclusions are matched per computer and per root (Windows paths, sibling
      names like `Pictures2`); end to end, excluding forgets the photos there, a
      rescan leaves them out, including brings them back, files are untouched.
- Agent protocol 5.

### Slice AW: XMP sidecars on another computer ✅

- [x] With `serve --write-xmp`, ratings, labels, keywords, titles and captions of photos
      kept on another computer go into the sidecars beside them there. The agent merges
      them into what the sidecar already says (`xmp::write_beside`, the code local
      photos use), so nothing else in it is lost.
- [x] **Opt-in on that computer:** `safelight agent allow-xmp` (`--off` to stop). An agent
      is read-only until then, and even so only writes beside a photo or video whose
      folder, links resolved, is shared.
- [x] **Nothing is lost while it's away:** photos to write wait in `pending_sidecars`
      (migration 12) and are written when the computer connects; a photo changed again
      during a write stays waiting; ones that can't be written (a drive unplugged) are
      tried again next time. `safelight write-xmp` queues such photos for the server.
- [x] The agent's folder watcher ignores sidecars, so writing them causes no rescans.
- [x] `safelight service install --write-xmp` (there was no way to turn it on for the
      service before).
- [x] Tests: waiting and generations; the agent refuses anything but photos in shared
      folders (`..` and links included); end to end, nothing is written until allowed,
      then at once, and a rating made while the computer is away arrives when it's back.
- Agent protocol 6.

### Slice AX: the agent as a Windows service ✅

- [x] `safelight service install --agent --at-boot` (administrator terminal): a real
      service, `SafelightAgent`, that starts with Windows whether or not anyone logs
      in, is restarted after a crash (5 s, 30 s, 60 s), and stops with an error, not
      a restart loop, when the server has removed the computer. Without `--at-boot`
      it's still the logon entry, which needs no administrator.
- [x] It runs as LocalSystem, so nothing an ordinary program can change decides what it
      runs or shares: the program is copied to `%ProgramFiles%\Safelight`, settings
      and tailnet keys move to `%ProgramData%\Safelight` (administrators and SYSTEM
      only), and `safelight agent share` etc. use those from an administrator
      terminal. Uninstalling gives them back to the user, still paired. A first
      install that fails leaves the previous setup as it was.
- [x] Fixed in the logon entry: the program's path was recorded in `\\?\` form, and
      starting it at once went through `cmd` with quoting it doesn't understand.
- [x] Fixed: whether a cataloged file is gone was checked on the server's disk, so
      identical copies on another computer swapped places every scan, and importing a
      kept photo took over its entry.
- [x] **Run under Wine 11** (the actual `safelight.exe` against a server on the Mac):
      pairing, browsing (unshared folders refused), keeping a folder, watching,
      exclusions, sidecars, import, originals on demand; the logon entry; the service's
      install, start, stop, update, refusal and uninstall. Wine doesn't enforce file
      permissions, restart crashed services or report changes in subfolders on macOS,
      so those three are unverified until it runs on a real Windows PC.

### Slice AY: scrolling past sliders on a phone ✅

- [x] The browser's sliders take a touch as soon as it lands, so a swipe to scroll
      Develop's panel changed whatever slider it started on (Contrast 0 → 77 in
      Chrome). On touch screens (`pointer: coarse`) the inputs in the Develop panel and
      the Inspector no longer take touches; `touch_slider.rs` moves a slider only after
      a clearly sideways drag (10 px, and 1.5× more across than down), by as much as
      the finger moves from there, so it never jumps to the finger. The whole labeled
      row can be dragged. Once sliding, the panel doesn't scroll; a touch the browser
      takes back puts the slider back.
- [x] The tone curve blocked scrolling and got a point wherever it was touched: now a
      tap adds one, dragging a point moves it, and any other swipe scrolls.
- [x] Checked in Chrome with touch emulation: vertical, off-thumb and diagonal swipes
      scroll and change nothing, taps and wobbles do nothing, sideways drags slide
      (also when they drift vertically later), the curve as above; a mouse on a desktop
      works as before.

### Slice AZ: phones and tablets ✅

Designed from four independent concepts (GPT 6.3 Astra, Gemini 4 Neon, Claude Fable 5.2,
and the implementer's) that agreed on the core: the photo first, one section of controls
at a time. The merged spec, then the finished code and screens, were reviewed by other
models before release.

- [x] **What the layout is** is decided in one place (`form.rs`): touch (the main pointer
      is a finger) or desktop, phone or tablet, controls beside the photo (landscape) or
      below it (portrait; on an upright tablet that makes a landscape photo 3.5× larger
      than a side panel would). Turning the device only restyles: the edit, its undo
      steps and the open section survive. A tablet can use the desktop layout instead
      (Library drawer), and back (status bar).
- [x] **Develop:** the panel's own sections, one at a time in a tray, picked from a rail
      (a dot marks those the edit uses; the open one's button closes the tray). One line
      per slider; while one moves the others step back and its value shows away from the
      finger; a double tap resets it. Undo, Redo, Before and the rest on top.
- [x] **Fingers on the photo** (`gestures.rs`): two always zoom and move it, with the
      tools too (they're placed by the same framing); a double tap is 100%, holding shows
      Before. Crop, Masks and Heal take one finger. A second finger calls off a stroke
      that was the start of a pinch, and no stroke is saved before it's finished; while
      a pen draws, touches are the hand and ignored. Opening Heal from 100% stays there.
- [x] **One photo:** swipe (it follows the finger), pinch, double tap, swipe down to the
      grid, tap to hide the bars; reject, stars and pick at the thumb, for that photo
      only; optionally on to the next after a pick or reject, with Undo.
- [x] **Grid:** three columns, a one-line bar (library, search, filter and sort, Select);
      a long press or Select picks photos, with a bar to flag, rate, edit, compare and
      more. The first one picked is the one Edit opens and Sync copies from; there Sync
      starts without crop, masks and repairs.
- [x] **Desktop** is as it was (the Develop panel pixel for pixel), but its toolbar and
      status bar no longer wrap in smaller windows.
- [x] Found on the way: the long press failed on iPhones (no `vibrate`); Develop stayed
      blank after the browser took the GPU away (phones do, in the background): it
      starts over now; the 100% view didn't follow a resized window.
- [x] Checked in Chrome with real touch events at five sizes (iPhone, iPhone SE, both
      ways up, iPad both ways up): 44 steps through culling, balancing tones, healing,
      masking, cropping, curves and syncing, and 14 awkward ones (leaving mid-stroke,
      turning while zoomed, a third finger...); GPU loss by crashing the GPU process.
- Not yet on a real iPhone or iPad, or with an Apple Pencil.

### Slice BA: importing without waiting

From trying an upload of 40 raws from a camera on a phone: everything was read twice, the
end said an import was already running, and there was nothing to do but watch.

- [x] **Stuck scans** (the error): macOS holds a program that opens Photo Booth's library
      until someone answers on the screen, for every new build. Those libraries are never
      opened (what was cataloged there stays), a folder that hasn't answered for two
      minutes is given up on, and imports wait for a scan instead of failing.
- [x] **Files are read once** (`safelight-core::peek`): size and the hash of the first
      256 KB tell whether the library has a file (`import_sources` keeps both), and the
      camera's thumbnail is in there too (CR2, CR3, NEF, ARW, RAF, RW2, JPEG...). 12 raws,
      280 MB: 3 MB read to show and check them, 283 MB in all. The whole file's hash is
      made while it's sent, and the import still compares whole files.
- [x] **No Preview button:** what's there shows when it's picked, new or not, from a phone,
      a card on the server or a paired computer; more as it's scrolled to.
- [x] **Imported as they arrive** (`shelf.rs`): every few seconds what came whole goes
      through the usual import. Card imports are cataloged as they go too. The grid stays
      where it is while photos come in around what's being looked at.
- [x] **In the background:** an upload belongs to the app, not the dialog, with a line to
      follow it by. It keeps the screen on, waits out lost connections, goes on after a
      server restart, and what a stopped server had received is imported when it starts.
- [x] Checked with real raws through a slow connection: cut for two minutes, the server
      killed halfway, stopped halfway, editing and scrolling meanwhile.
- Not kept on the phone first (reading once made that unnecessary). A page can't go on
  once the phone locks or another app is in front: that takes a native app.

### Slice BB: as bright as Lightroom

Unedited raws came out about 1.5 stops darker than the camera's JPEG (median of 40 from a
T5i): they were on Safelight's own profile, which didn't open the mid-tones (0.9 EV), and
CR2s say nothing about the exposure Lightroom adds for the camera (0.35 EV). The rest is
mostly the camera's Auto Lighting Optimizer, which Lightroom doesn't apply either.

- [x] **The camera's profile is the default** where there is one.
- [x] **Safelight's own profile** uses Camera Raw's default curve: within about 0.1 EV of
      Adobe Standard on 16 photos from three cameras.
- [x] **Per-camera exposure** (`safelight-pipeline::baseline`): 280 bodies from RAWmakase's
      MIT-licensed table, the make's median for others. Adobe's Canon values follow the
      white level, so one number per body gives all eight Lightroom wrote for the T5i.
      Converted DNGs record it (`BaselineExposure`), and ones converted before get it too.
- [x] **Process version 3**, so saved edits look as they did. Copying a Lightroom edit onto
      a new photo doesn't bring the old brightness along.
- [x] Previews of unedited raws are made again in the background after the update.
- Not covered: Fujifilm's DR200/DR400 and Canon's Highlight Tone Priority, which expose
  darker on purpose.

### Later in this stage

- Trying it on a real Windows PC, with a real Tailscale key, and uploading from a real
  iPhone.

## Findings log

- **rawler's DNG decoder ignores `dummy`** and decompresses the full sensor image just to
  report dimensions. Reading `DefaultCropSize` from the raw IFD instead made import ~6×
  faster (28 s → 4.3 s for the test library). Other decoders honor `dummy`.
- Import ran files in parallel, so which of two identical card files kept its name
  depended on timing. Now decided by source path order (a later-arriving duplicate with
  an earlier path renames the written file), covered by a 10-round test.
- Rotating previews *after* downscaling (not before) saves ~200 ms per rotated 45 MP image.
- DNG `BaselineExposure` lives in the root IFD; rawler's `RawImage::dng_tags` only holds
  raw-IFD tags, so read it via `decoder.ifd(WellKnownIFD::Root)`.
- Developing at half size and then downscaling wasted ~25% of import CPU; shrinking the
  scene-linear image first (exact area average) took a full import from 59 s to 45 s.
- Embedded DNG previews reflect Lightroom's develop settings at the time the DNG was last
  updated, so today's thumbnails already look "edited".

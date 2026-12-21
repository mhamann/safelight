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
- [ ] XMP sidecars: read on import; optionally write ratings/keywords back for interop.
- [ ] Videos (MOV/MP4): catalog with poster frames (338 of the Lightroom catalog's entries are videos or missing files).
- [ ] Smart collections (store a `PhotoFilter` as JSON; the schema already allows it).
- [ ] Filesystem watcher (`notify`) so new imports appear without a manual scan.
- [ ] HEIF/AVIF decode (phone photos) — metadata already works.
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
- [ ] Session list + "sign out other devices" in the UI; per-user permissions (viewer vs. editor).
- [ ] Embed the built web app in the server binary (single-file deploy).
- [ ] Filmstrip in loupe; compare/survey views (side-by-side culling).
- [ ] Page grid results for very large libraries (>100k) instead of one response.
- [ ] Phone layout (the panels currently just hide under 900 px).
- [ ] Exclude-folder setting (e.g. app cache folders like `LightCraft Library/thumbs`).

## Stage 3: Raw pipeline & working proxies

- `safelight-pipeline`: rawler decode → demosaic → camera matrix → linear wide-gamut working space.
- Generate cached working proxies (≈2560 px, half-float, compressed) — Safelight's "smart previews".
- **Replaces embedded previews for display.** Lightroom-converted DNGs only embed a
  1024 px preview, so sharp full-screen previews for most of this library depend on this stage.
- Native full-res export (JPEG, TIFF; optional DNG via rawler's writer — matches the
  current Lightroom "convert to DNG on import" workflow, but stays opt-in).

## Stage 4: Develop v1 (global, GPU)

- WB, exposure, contrast, highlights/shadows/whites/blacks, tone curve, HSL, vibrance/saturation.
- Live histogram, before/after (split + side by side), history & snapshots, presets,
  copy/paste & sync settings.
- Golden-image tests: WASM preview vs native export must match.

## Stage 5: Develop v2

- Auto tone, crop/straighten, sharpening & noise reduction, lens corrections (lensfun),
  DCP camera profiles, Lightroom preset (`.xmp`) import, map Lightroom develop settings.

## Stage 6: Advanced

- Brush/gradient masks, AI subject/sky masks (ONNX via `ort`), HDR merge, panorama, AI denoise.

## Later

- MCP server (let Claude drive the library), PWA for phones, optional Tauri desktop shell.

## Findings log

- **rawler's DNG decoder ignores `dummy`** and decompresses the full sensor image just to
  report dimensions. Reading `DefaultCropSize` from the raw IFD instead made import ~6×
  faster (28 s → 4.3 s for the test library). Other decoders honor `dummy`.
- Rotating previews *after* downscaling (not before) saves ~200 ms per rotated 45 MP image.
- Embedded DNG previews reflect Lightroom's develop settings at the time the DNG was last
  updated, so today's thumbnails already look "edited".

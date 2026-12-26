# Safelight

A self-hosted photo library and raw editor, written in Rust. Point it at your photo
folders (local disk or network share); it catalogs them in seconds and never modifies
your originals.

**Status:** Stage 4 in progress (catalog, CLI, server, web app, raw pipeline, export, editing on the GPU). See [ROADMAP.md](ROADMAP.md).

## Quick start

```sh
cargo build --release
alias safelight=./target/release/safelight

safelight add ~/Pictures                 # register a folder and scan it
safelight ls --on 2025-12-25             # photos from a day
safelight ls christmas --rating 3+       # full-text search + filters
safelight show ~/Pictures/2025/IMG_6121.dng
safelight rate 5 59                      # ids, ranges (10-20), lists, or file paths
safelight keyword add "People/Charlotte" 59
safelight collection add "Cards/Christmas 2025" 59
safelight import-lightroom ~/Pictures/Lightroom/"Lightroom Catalog.lrcat" --dry-run   # ratings, keywords, collections, edits
safelight import-presets ~/Downloads/presets   # Lightroom / Camera Raw .xmp presets
safelight scan                           # pick up new, moved, changed, missing files
safelight import /Volumes/EOS_DIGITAL --to ~/Pictures --dng   # card → YYYY/YYYY-MM-DD, verified
safelight export 59 -o ~/Desktop         # full-res JPEG with EXIF (--size 2048, --tiff)
safelight previews --source always       # re-develop every raw preview
```

## Web app

```sh
rustup target add wasm32-unknown-unknown
cargo install trunk --version 0.21.14 --locked   # 0.22 needs Rust 1.96+
(cd crates/safelight-web && trunk build --release)
safelight serve                                  # http://127.0.0.1:7420
```

The first time you open it from the same computer, it asks you to create an account
(or run `safelight user add <name>`; also `user ls`, `user rm`, `user passwd`). Everything
except the sign-in page then requires signing in, so `--addr 0.0.0.0:7420` is safe on your
home network. For access from outside, put it behind an HTTPS reverse proxy (cookies are
marked `Secure` automatically when the proxy sends `X-Forwarded-Proto: https`). For UI work, run `safelight serve` and
`trunk serve` (in `crates/safelight-web`, port 8080) side by side; trunk proxies the API.

The catalog lives at `~/Library/Application Support/Safelight/catalog.sqlite` (macOS)
or `~/.local/share/safelight/` (Linux); override with `--catalog` or
`SAFELIGHT_CATALOG`. Keep it on a local disk. Photos can be anywhere.

Develop (`D`) edits on your device's GPU when the browser has WebGPU (current Chrome,
Edge, Safari 26+): the photo's editing proxy (~8 MB) downloads once and every slider move
is rendered locally. Until it arrives, or without WebGPU, the server renders instead;
the "Rendering:" line under the sliders shows which, and clicking it switches. Click
the photo (or press `Z`) for 100% (also rendered on the GPU), ⌘Z / ⌘⇧Z to undo/redo, `\` for before/after; the
panel has a live histogram, presets, sync to the selection, snapshots and history. Proxies
are cached next to the catalog (`catalog.proxies/`, 4 GB by default;
`safelight serve --proxy-cache-mb N`).

Lens corrections use Adobe's installed lens profiles. Raw photos open on the camera's profile (Adobe Standard, from the DNG or Adobe's installed profiles) as bright as in Lightroom; without one they get Safelight's own, which is about as bright. Crop & straighten with `R`; Auto buttons set white balance and tone; Detail sharpens and reduces noise (judge it at 100%); Curve and Color mixer work like Lightroom's; Masks add linear, radial, brush, subject and sky local adjustments; `Q` heals or clones away spots. Highlights and Shadows act locally (process version 2): bright skies come down and
shadows open up without flattening their detail. Edits made before this keep the
older global curves until you click "Update to v2".

Select bracketed raws (2–9) and click Merge → HDR (or `safelight hdr <photos>`), or
overlapping raws (2–30) and click Panorama (`safelight pano <photos>`). The result is a
DNG beside the middle shot, added to the library, that edits like any raw (pull
Highlights on an HDR to bring back the bright areas; a panorama opens cropped to its
covered area).

Denoise (Inspector → Enhance, or `safelight denoise <photos>`) runs SCUNet, a downloaded
model (`safelight models fetch scunet`, 77 MB, Apache-2.0), and writes a
`-Denoised.dng` beside the raw: about a minute per 20 MP on the CPU.

People masks (face skin, body skin, eyebrows, eye sclera, iris, lips, teeth, hair,
clothes, whole person) need `safelight models fetch people` (32 MB: YuNet, EasyPortrait,
MediaPipe; all permissively licensed).

Subject masks need a detection model, downloaded once with `safelight models fetch`
(U²-Netp, 4.6 MB; `safelight models fetch isnet` gets ISNet, 179 MB, for cleaner edges).
Models live in `models/` next to the default catalog, or in `SAFELIGHT_MODELS`. Sky masks
need no model. Each photo's detection is made once (about 0.5 to 2 seconds) and cached.

Loupe and Develop have a filmstrip of the current scope along the bottom: click to
switch photos, ⌘-click to add photos to the selection (for Sync), wheel to scroll, `F6`
to hide it. Develop preloads the photos on either side, so stepping through a shoot
with ←/→ stays quick.

## On a phone or tablet

Open the same address (on an iPhone or iPad: Share → Add to Home Screen). Touch screens get
their own layout:

- **Grid:** tap a photo to open it, long-press (or Select) to pick several.
- **A photo:** swipe for the next one, pinch or double-tap to zoom, tap to hide the bars.
- **Develop:** pick a section from the row of buttons and drag its sliders sideways (tap the
  open section's button to give the photo the room). Double-tap a slider to reset it. On the photo: two
  fingers zoom and move it, a double tap shows 100%, holding shows it before the edit.

On a tablet with a keyboard and trackpad, Library → Desktop layout switches to the desktop's.

## Other computers and phones

A computer elsewhere (Mac, Windows or Linux) can lend its memory cards, drives and
folders to the library. On it, run:

```sh
safelight agent pair https://studio.tail1234.ts.net:8443   # shows a code
```

Enter the code in Safelight under Devices → Add a computer. Then
`safelight agent share ~/Pictures/Trip` for folders (cards and external drives are always
offered, nothing else is), and keep it connected with `safelight agent run`, or in the
background with `safelight service install --agent` (on Windows that starts it when you
log in; add `--at-boot`, in an administrator terminal, for a Windows service that runs
from startup). In the
Import dialog, "From" now lists that computer: browse it, see what is new, Import. Only photos
the library doesn't have are copied over, resumably and checked by hash.

"Add without copying" instead keeps a folder's photos on that computer: previews and
metadata come over, originals are fetched when needed, and "⊘" in the sidebar leaves a
subfolder out. Safelight only reads there unless you run `safelight agent allow-xmp`; then,
if the server runs with `--write-xmp` (`safelight service install --write-xmp`), ratings,
labels, keywords, titles and captions are also written into XMP sidecars beside those
photos.

**Without putting that computer on your tailnet:** give it an auth key instead, and the
agent joins with a Tailscale node of its own (no Tailscale app needed; this uses the
experimental `tailscale` Rust crate):

```sh
safelight agent pair https://studio.tail1234.ts.net:8443 --tailscale-key tskey-auth-…
```

Make the key in the Tailscale admin console (Settings → Keys) with a tag, say
`tag:safelight-agent`, and limit the tag in your policy file to the Safelight server's
port, e.g.:

```json
"tagOwners": { "tag:safelight-agent": ["autogroup:admin"] },
"grants": [
  { "src": ["tag:safelight-agent"], "dst": ["studio"], "ip": ["tcp:8443"] }
]
```

(If your policy still has the default allow-everything rule, the tag can reach
everything; replace that rule with your own grants first.)

From a phone or tablet, tap the upload button (or Import → From → "This device" anywhere)
and pick photos from the camera roll, a card, or a camera plugged into it:

- They show at once, with those the library already has marked. Only the first 256 KB of
  each file is read for that; the rest is read once, while it's sent.
- Import goes on in the background: look around, rate and edit meanwhile, and photos show
  up as they arrive. Tap the progress line to see how it's going or to stop. What has
  arrived by then stays.
- Keep Safelight open and on screen until it's done (it keeps the screen on): phones stop
  web pages in the background. A lost connection is waited out; after about two minutes it
  pauses, and Continue goes on from there.

Cards and folders on the server or a paired computer work the same way.

## Layout

| Crate | Purpose |
|---|---|
| `safelight-core` | Shared types (WASM-safe): photos, filters, flags, labels |
| `safelight-decode` | Metadata + embedded previews from raw/DNG/JPEG/TIFF/PNG/WebP |
| `safelight-pipeline` | Raw decode, color, the develop pipeline (CPU reference), local tone mapping, editing proxies |
| `safelight-gpu` | The develop pipeline in WGSL (wgpu), golden-tested against the CPU |
| `safelight-segment` | Subject detection (U²-Net family via pure-Rust tract) and sky detection |
| `safelight-catalog` | SQLite catalog, scanner, search, keywords, collections, Lightroom import |
| `safelight-protocol` | Wire types shared by server and browser (postcard over WebSocket) |
| `safelight-server` | axum server: WebSocket API, preview HTTP, live sync, background scans |
| `safelight-web` | Leptos/WASM web app (built with trunk) |
| `safelight-agent` | `safelight agent`: connects another computer to the server (pairing, browsing, uploads; optionally its own tailnet node) |
| `safelight-cli` | The `safelight` command, including `safelight serve` |

## Development

```sh
cargo test --workspace
SAFELIGHT_SAMPLES=/path/to/raws cargo test -p safelight-decode real_samples -- --nocapture
cargo run --release -p safelight-decode --example probe -- FILE...   # per-stage timings
SAFELIGHT_SAMPLES=/path/to/raws cargo test -p safelight-gpu -- --nocapture   # GPU vs CPU
```

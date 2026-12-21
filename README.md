# Safelight

A self-hosted photo library and raw editor, written in Rust. Point it at your photo
folders (local disk or network share); it catalogs them in seconds and never modifies
your originals.

**Status:** Stage 1 (catalog engine + CLI). See [ROADMAP.md](ROADMAP.md).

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
safelight import-lightroom ~/Pictures/Lightroom/"Lightroom Catalog.lrcat" --dry-run
safelight scan                           # pick up new, moved, changed, missing files
```

The catalog lives at `~/Library/Application Support/Safelight/catalog.sqlite` (macOS)
or `~/.local/share/safelight/` (Linux); override with `--catalog` or
`SAFELIGHT_CATALOG`. Keep it on a local disk. Photos can be anywhere.

## Layout

| Crate | Purpose |
|---|---|
| `safelight-core` | Shared types (WASM-safe): photos, filters, flags, labels |
| `safelight-decode` | Metadata + embedded previews from raw/DNG/JPEG/TIFF/PNG/WebP |
| `safelight-catalog` | SQLite catalog, scanner, search, keywords, collections, Lightroom import |
| `safelight-cli` | The `safelight` command |

## Development

```sh
cargo test --workspace
SAFELIGHT_SAMPLES=/path/to/raws cargo test -p safelight-decode real_samples -- --nocapture
cargo run --release -p safelight-decode --example probe -- FILE...   # per-stage timings
```

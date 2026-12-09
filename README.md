# filmpack

Content-aware, verifiable archive format (`.film`) for film-set DIT work,
dailies delivery and cold archival.

## Modes
- `vault` — 100% bit-exact. Docs/audio/stills are Zstd-compressed (falls back to
  raw if that doesn't shrink them), camera video is stored untouched, identical
  files are stored once. Every file is BLAKE3-checked on unpack.
- `ship` — docs/audio stay bit-exact; video becomes a 10-bit HEVC `.mov` proxy
  (≤1920 wide, timecode + reel name + audio kept, optional LUT burn-in). The
  master's BLAKE3 is kept in the manifest so `verify-masters` can check the
  originals later.

## Commands
```
filmpack pack <DIR> -o <OUT.film> --mode vault|ship [--zstd-level N] [--lut FILE] [--encoder cpu|nvenc] [--force]
filmpack unpack <ARCHIVE.film> -o <DIR> [--only PATH ...] [--force]
filmpack inspect <ARCHIVE.film> [--json]
filmpack verify-masters <ARCHIVE.film> --vault <MASTER_DIR>
```
Exit codes: 0 = ok, 1 = verification found mismatches/missing files, 2 = error.

## Format (v1)
`[header 24B][payloads][zstd JSON manifest][footer 40B]` — see `src/format.rs`.
The footer's BLAKE3 covers the compressed manifest bytes. Payload offsets are
absolute, so single files extract with one seek.

## Codecs (both modes unless noted)
| Files | Stored as | Notes |
|---|---|---|
| docs, logs, LUTs, PNG, DPX, other | Zstd (raw if it doesn't shrink) | |
| `.wav` `.bwf` `.aiff` (PCM 8/16/24/32-bit, 32-bit float, RF64) | WavPack | header + trailing chunks (`bext`, `iXML`, custom) kept inside the `.wv`; payload is a standard WavPack file that stock `wvunpack` restores bit-exactly |
| `.jpg` | Lepton | bit-exact JPEG recompression |
| uncompressed `.tif` / `.bmp` (8/16-bit, 1-4 channels) | lossless JPEG-XL pixels + original header bytes | stills up to 512 MiB; larger use Zstd |
| camera video / raw in vault mode | raw, or zero-run collapsed if it has ≥256 KiB of zero blocks | |
| video in ship mode | 10-bit HEVC proxy | |

**Every specialised codec is decoded again right after encoding during `pack`**;
if the result isn't bit-identical (or isn't smaller) the file is stored with
Zstd/raw instead. A codec bug can cost compression, never data.

Third-party code: WavPack 5.6.0 (BSD-3-Clause, vendored in `vendor/wavpack`),
lepton_jpeg (Apache-2.0), zune-jpegxl / jxl-oxide (MIT/Apache-2.0).

## Status
Milestones 1-2 done. `.braw`/`.r3d` in ship mode are recorded hash-only until
`braw-bridge` (Milestone 3). PNG is Zstd only (see the open licensing question
in the Milestone 2 notes).

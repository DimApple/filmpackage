# filmpack

Content-aware, verifiable archive format (`.film`) for film-set DIT work,
dailies delivery and cold archival.

## Modes
- `vault` — 100% bit-exact. Docs/audio/stills are Zstd-compressed (falls back to
  raw if that doesn't shrink them), camera video is stored untouched, identical
  files are stored once. Every file is BLAKE3-checked on unpack.
- `ship` — docs/audio/stills stay bit-exact; video and Blackmagic RAW become a
  10-bit HEVC `.mov` proxy (≤1920 wide, timecode + reel name + audio kept,
  optional LUT burn-in). The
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
| numbered DPX / TIFF frame sequences (`shot.0001.dpx`, …) | one FFV1 stream per ≤1000 frames + each frame's header bytes | RAWcooked-style; see below |
| docs, logs, LUTs, PNG, single DPX, other | Zstd (raw if it doesn't shrink) | |
| `.wav` `.bwf` `.aiff` (PCM 8/16/24/32-bit, 32-bit float, RF64) | WavPack | header + trailing chunks (`bext`, `iXML`, custom) kept inside the `.wv`; payload is a standard WavPack file that stock `wvunpack` restores bit-exactly |
| `.jpg` | Lepton | bit-exact JPEG recompression |
| uncompressed `.tif` / `.bmp` (8/16-bit, 1-4 channels) | lossless JPEG-XL pixels + original header bytes | stills up to 512 MiB; larger use Zstd |
| camera video / raw in vault mode | raw, or zero-run collapsed if it has ≥256 KiB of zero blocks | |
| video in ship mode | 10-bit HEVC proxy | |
| `.braw` in ship mode | 10-bit HEVC proxy decoded by `braw-bridge` | hash-only if the bridge isn't installed |

**Every specialised codec is decoded again right after encoding during `pack`**;
if the result isn't bit-identical (or isn't smaller) the file is stored with
Zstd/raw instead. A codec bug can cost compression, never data.

Third-party code: WavPack 5.6.0 (BSD-3-Clause, vendored in `vendor/wavpack`),
lepton_jpeg (Apache-2.0), zune-jpegxl / jxl-oxide (MIT/Apache-2.0).

## Image sequences (DPX / TIFF)
Files in the same folder named `<prefix><number>.dpx|tif|tiff` form a sequence.
Each frame is split into *header | pixels | trailer*; the pixels of all frames
go into one lossless FFV1 video, the header/trailer bytes into a zstd side
table. Supported: uncompressed DPX 8/16-bit and 10/12-bit "filled" (methods A
and B), RGB / RGBA / luma, either byte order; uncompressed 8/16-bit TIFF.
After packing, every frame is rebuilt from the archive and checked against its
BLAKE3; anything unusual (a frame of a different size, compressed TIFF, stray
bits in DPX padding) makes that sequence fall back to per-file storage, with a
note saying why. Needs `ffmpeg` (pack and unpack). ffmpeg's FFV1 encoder uses
roughly 0.5 GB of RAM at 2K and 1.6 GB at 4K, independent of sequence length.

## Blackmagic RAW (`braw-bridge`)
`bridges/braw-bridge` is a small C++20 program built against Blackmagic's RAW
SDK; filmpack runs it to read `.braw` metadata, decode frames (CUDA/OpenCL/Metal
GPU when available, CPU otherwise; a failed GPU decode is retried on the CPU)
and pipe them into ffmpeg. See `bridges/braw-bridge/README.md` to build it.
filmpack finds it via `FILMPACK_BRAW_BRIDGE`, next to the `filmpack`
executable, or on `PATH`. The proxy keeps the clip's name (`A001_C0001.mov`),
start timecode, reel name, frame count, all audio channels and the camera's
metadata, and is checked against the master after encoding.

## Status
Milestones 1-3 done. `.r3d` is recorded hash-only (no bridge). PNG is Zstd only
(see the open licensing question in the Milestone 2 notes).

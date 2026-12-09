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

## Status
Milestone 1 done. `.braw`/`.r3d` in ship mode are recorded hash-only until
`braw-bridge` (Milestone 3). Audio/stills use Zstd until Milestone 2.

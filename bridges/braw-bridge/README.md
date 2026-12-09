# braw-bridge

A small helper program that lets `filmpack` read Blackmagic RAW (`.braw`)
clips through Blackmagic's own SDK. filmpack never links the SDK; it runs
`braw-bridge` and reads its output.

```
braw-bridge probe  <clip.braw> [--max-width N]     # one line of JSON: size, fps, frames, timecode, reel, audio, metadata
braw-bridge frames <clip.braw> [--max-width N] [--pipeline auto|cpu|cuda|opencl|metal] [--first F] [--count C]
                                                   # one JSON header line, then raw rgb48le frames on stdout
braw-bridge audio  <clip.braw>                     # raw little-endian PCM on stdout
braw-bridge version
```
`--max-width` picks the SDK's cheapest decode scale (full/half/quarter/eighth)
that is still at least that wide. `--pipeline auto` uses the best GPU the SDK
finds and falls back to the CPU.

## The SDK is not in this repository

Blackmagic's licence lets us ship the SDK's *runtime libraries* with our
program, but not the SDK itself (headers, samples). Install it yourself:

- **Linux:** the "Blackmagic RAW" download for Linux contains an `.rpm`;
  the SDK is inside it at `usr/lib64/blackmagic/BlackmagicRAWSDK`
  (extract with `rpm2cpio blackmagic-raw-*.rpm | cpio -idm`, or install the rpm).
- **Windows:** run the "Blackmagic RAW" installer; the SDK lands in
  `C:\Program Files (x86)\Blackmagic Design\Blackmagic RAW\Blackmagic RAW SDK`.

## Build

```
cmake -S bridges/braw-bridge -B build/braw-bridge -DCMAKE_BUILD_TYPE=Release -DBRAW_SDK_DIR=/path/to/BlackmagicRAWSDK
cmake --build build/braw-bridge --config Release
```
(`BRAW_SDK_DIR` can be left out if the SDK is in one of its standard places.)
Windows needs Visual Studio's C++ tools; the build runs MIDL on the SDK's
`BlackmagicRawAPI.idl`.

The build folder then holds `braw-bridge` (or `braw-bridge.exe`) and a
`BlackmagicRawAPI/` folder with the SDK's runtime libraries. Copy **both** next
to `filmpack` and it will be found automatically.

## Testing with a real clip

```
FILMPACK_BRAW_BRIDGE=build/braw-bridge/braw-bridge FILMPACK_TEST_BRAW=/path/to/clip.braw cargo test --test braw
```
The Linux "Blackmagic RAW" download includes a short sample clip at
`BlackmagicRAWSpeedTest/profile.braw` that works for this.

## Tested
- Linux x86-64, SDK 6.1, CPU pipeline: probe, frames, audio, and the full
  filmpack ship-mode proxy round trip on `profile.braw`.
- Windows: cross-compiled and linked with MinGW as a compile check only.
  Not yet built with MSVC or run on Windows.
- GPU pipelines (CUDA/OpenCL): not tested (no GPU in the build machine).

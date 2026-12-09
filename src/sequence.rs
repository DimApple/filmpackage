//! Numbered image sequences (DPX / TIFF) stored as one FFV1 stream plus
//! per-frame "header sidecars" (the RAWcooked pattern).
//!
//! A film scan is thousands of files that differ only in their pixels and a
//! few header bytes (frame number, timecode). Each frame is split into
//!   header bytes | pixel data | trailing bytes
//! The pixel data of every frame goes, losslessly, into a single FFV1 video
//! (much smaller than the frames); the header and trailing bytes go into a
//! zstd-compressed side table. Unpacking puts each file back together byte
//! for byte, and pack checks exactly that before it keeps the result.
//!
//! Payload layout (all integers little-endian):
//!   b"FSEQ0001"
//!   Matroska/FFV1 stream            (mkv_len bytes)
//!   zstd(side table)                (env_len bytes)
//!   u64 mkv_len, u64 env_len, b"FSEQEND\0"
//! Side table: u32 json_len, JSON {layout, frames}, then per frame
//!   u32 header_len, header bytes, u32 trailer_len, trailer bytes.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::codecs::image;

pub const MAGIC: &[u8; 8] = b"FSEQ0001";
pub const END: &[u8; 8] = b"FSEQEND\0";
/// Frames per payload: keeps the side table small and lets `--only` pull a
/// few frames without decoding a whole reel.
pub const MAX_FRAMES_PER_PAYLOAD: usize = 1000;
/// Fewer frames than this aren't worth treating as a sequence.
pub const MIN_FRAMES: usize = 2;
/// Refuse absurd frames (a corrupt header must not make us allocate 1 TB).
const MAX_FRAME_BYTES: u64 = 2 << 30;
const MAX_SIDECAR_BYTES: u64 = 256 << 20;

// ---------------------------------------------------------------------------
// Grouping by file name
// ---------------------------------------------------------------------------

/// `dir/shot_v001.0042.dpx` -> (`dir/shot_v001.`, 42, `dpx`).
pub fn split_frame_name(rel: &str) -> Option<(String, u64, String)> {
    let dot = rel.rfind('.')?;
    let ext = rel[dot + 1..].to_ascii_lowercase();
    if !matches!(ext.as_str(), "dpx" | "tif" | "tiff") {
        return None;
    }
    let stem = &rel[..dot];
    let digits = stem.bytes().rev().take_while(u8::is_ascii_digit).count();
    if digits == 0 || digits > 12 {
        return None;
    }
    let prefix = &stem[..stem.len() - digits];
    let number = stem[stem.len() - digits..].parse().ok()?;
    Some((prefix.to_owned(), number, ext))
}

/// Group relative paths into sequences: same folder, same name prefix, same
/// extension, at least `MIN_FRAMES` frames, ordered by frame number, split
/// into payload-sized chunks. Returns indices into `rels`.
pub fn find_sequences(rels: &[&str]) -> Vec<Vec<usize>> {
    let mut groups: BTreeMap<(String, String), Vec<(u64, usize)>> = BTreeMap::new();
    for (i, rel) in rels.iter().enumerate() {
        if let Some((prefix, n, ext)) = split_frame_name(rel) {
            groups.entry((prefix, ext)).or_default().push((n, i));
        }
    }
    let mut out = Vec::new();
    for (_, mut frames) in groups {
        if frames.len() < MIN_FRAMES {
            continue;
        }
        frames.sort();
        for chunk in frames.chunks(MAX_FRAMES_PER_PAYLOAD) {
            if chunk.len() >= MIN_FRAMES {
                out.push(chunk.iter().map(|&(_, i)| i).collect());
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Frame layouts
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Packing {
    /// One byte per sample.
    U8,
    /// Two bytes per sample.
    U16 { big_endian: bool },
    /// DPX 10-bit "filled": three samples per 32-bit word. Method A leaves the
    /// two spare bits at the bottom, method B at the top.
    Dpx10 { big_endian: bool, method_b: bool },
    /// DPX 12-bit "filled": one sample per 16-bit word. Method A leaves the
    /// four spare bits at the bottom, method B at the top.
    Dpx12 { big_endian: bool, method_b: bool },
}

/// How a frame's pixel data is laid out in the file. Two frames can share an
/// FFV1 stream only if their layouts are identical.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Layout {
    pub width: u32,
    pub height: u32,
    /// 1 (grey), 3 (RGB) or 4 (RGBA), interleaved, in file order.
    pub channels: u8,
    pub packing: Packing,
    /// Bytes per row in the file, including any padding (which must be zero).
    pub row_bytes: u64,
}

impl Layout {
    pub fn data_len(&self) -> u64 {
        self.row_bytes * u64::from(self.height)
    }

    fn pixels(&self) -> usize {
        self.width as usize * self.height as usize
    }

    /// The ffmpeg raw pixel format the frame is handed to FFV1 in.
    pub fn pix_fmt(&self) -> &'static str {
        use Packing::*;
        match (self.channels, self.packing) {
            (1, U8) => "gray",
            (1, U16 { .. }) => "gray16le",
            (1, Dpx10 { .. }) => "gray10le",
            (1, Dpx12 { .. }) => "gray12le",
            (3, U8) => "bgr0",
            (4, U8) => "bgra",
            (3, U16 { .. }) => "gbrp16le",
            (4, U16 { .. }) => "gbrap16le",
            (3, Dpx10 { .. }) => "gbrp10le",
            (4, Dpx10 { .. }) => "gbrap10le",
            (3, Dpx12 { .. }) => "gbrp12le",
            (4, Dpx12 { .. }) => "gbrap12le",
            _ => unreachable!("layouts are validated on parse"),
        }
    }

    /// Size of one frame in `pix_fmt`.
    pub fn raw_len(&self) -> usize {
        match (self.channels, self.packing) {
            (1, Packing::U8) => self.pixels(),
            (1, _) => self.pixels() * 2,
            (_, Packing::U8) => self.pixels() * 4,
            (c, _) => self.pixels() * 2 * c as usize,
        }
    }

    fn valid(&self) -> bool {
        self.width > 0
            && self.height > 0
            && matches!(self.channels, 1 | 3 | 4)
            && self.data_len() <= MAX_FRAME_BYTES
            && self.raw_len() as u64 <= MAX_FRAME_BYTES * 2
    }
}

/// Where the pixels sit inside one particular frame file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameParse {
    pub layout: Layout,
    pub data_offset: u64,
}

/// Recognise a frame we know how to split, from the whole file's bytes.
pub fn parse_frame(data: &[u8]) -> Option<FrameParse> {
    let parsed = if data.starts_with(b"SDPX") || data.starts_with(b"XPDS") {
        parse_dpx(data)?
    } else if data.starts_with(b"II*\0") || data.starts_with(b"MM\0*") {
        parse_tiff(data)?
    } else {
        return None;
    };
    let end = parsed.data_offset.checked_add(parsed.layout.data_len())?;
    (parsed.layout.valid() && end <= data.len() as u64).then_some(parsed)
}

fn parse_tiff(d: &[u8]) -> Option<FrameParse> {
    let r = image::find_raster(d)?;
    let packing = match r.bytes {
        1 => Packing::U8,
        2 => Packing::U16 { big_endian: r.big_endian },
        _ => return None,
    };
    let row_bytes = u64::from(r.width) * u64::from(r.channels) * u64::from(r.bytes) + u64::from(r.row_pad);
    Some(FrameParse {
        layout: Layout { width: r.width, height: r.height, channels: r.channels, packing, row_bytes },
        data_offset: r.offset as u64,
    })
}

fn parse_dpx(d: &[u8]) -> Option<FrameParse> {
    if d.len() < 820 {
        return None;
    }
    let be = d.starts_with(b"SDPX");
    let u16_at = |o: usize| {
        let b = [d[o], d[o + 1]];
        if be { u16::from_be_bytes(b) } else { u16::from_le_bytes(b) }
    };
    let u32_at = |o: usize| {
        let b = [d[o], d[o + 1], d[o + 2], d[o + 3]];
        if be { u32::from_be_bytes(b) } else { u32::from_le_bytes(b) }
    };
    let header_offset = u32_at(4);
    let elements = u16_at(770);
    let width = u32_at(772);
    let height = u32_at(776);
    let sign = u32_at(780);
    let descriptor = d[800];
    let bits = d[803];
    let packing_field = u16_at(804);
    let encoding = u16_at(806);
    let element_offset = u32_at(808);
    let eol_pad = u32_at(812);

    if elements != 1 || sign != 0 || encoding != 0 {
        return None;
    }
    if eol_pad != 0 && eol_pad != u32::MAX {
        return None;
    }
    let channels: u8 = match descriptor {
        6 => 1,  // luma
        50 => 3, // RGB
        51 => 4, // RGBA
        _ => return None,
    };
    let comps = u64::from(width) * u64::from(channels);
    let words4 = |bytes: u64| bytes.div_ceil(4) * 4;
    let (packing, row_bytes) = match (bits, packing_field) {
        (8, _) => (Packing::U8, words4(comps)),
        (16, _) => (Packing::U16 { big_endian: be }, words4(comps * 2)),
        (10, 1) | (10, 2) => (
            Packing::Dpx10 { big_endian: be, method_b: packing_field == 2 },
            comps.div_ceil(3) * 4,
        ),
        (12, 1) | (12, 2) => (
            Packing::Dpx12 { big_endian: be, method_b: packing_field == 2 },
            words4(comps * 2),
        ),
        _ => return None,
    };
    let data_offset = if element_offset != 0 && element_offset != u32::MAX { element_offset } else { header_offset };
    if data_offset < 820 {
        return None;
    }
    Some(FrameParse {
        layout: Layout { width, height, channels, packing, row_bytes },
        data_offset: u64::from(data_offset),
    })
}

// ---------------------------------------------------------------------------
// File pixels <-> ffmpeg raw frames (exact inverses of each other)
// ---------------------------------------------------------------------------

/// Plane order ffmpeg uses for planar RGB: G, B, R (, A).
const GBR_FROM_RGB: [usize; 4] = [1, 2, 0, 3];

/// Convert a frame's pixel bytes to ffmpeg's raw format. Returns `None` if
/// the file has non-zero padding bits/bytes we could not reproduce.
pub fn to_raw(l: &Layout, src: &[u8], raw: &mut Vec<u8>) -> Option<()> {
    raw.clear();
    raw.resize(l.raw_len(), 0);
    let (w, h, ch) = (l.width as usize, l.height as usize, l.channels as usize);
    let row = l.row_bytes as usize;
    let px = w * h;
    let mut samples: Vec<u16> = Vec::new();
    for y in 0..h {
        let r = &src[y * row..(y + 1) * row];
        let used = match l.packing {
            Packing::U8 => {
                for x in 0..w {
                    let s = &r[x * ch..x * ch + ch];
                    let o = &mut raw[(y * w + x) * if ch == 1 { 1 } else { 4 }..];
                    match ch {
                        1 => o[0] = s[0],
                        3 => o[..4].copy_from_slice(&[s[2], s[1], s[0], 0]),
                        _ => o[..4].copy_from_slice(&[s[2], s[1], s[0], s[3]]),
                    }
                }
                w * ch
            }
            Packing::U16 { big_endian } => {
                samples.clear();
                samples.extend(r[..w * ch * 2].chunks_exact(2).map(|b| {
                    if big_endian { u16::from_be_bytes([b[0], b[1]]) } else { u16::from_le_bytes([b[0], b[1]]) }
                }));
                put_planar(raw, &samples, y, w, ch, px);
                w * ch * 2
            }
            Packing::Dpx12 { big_endian, method_b } => {
                samples.clear();
                for b in r[..w * ch * 2].chunks_exact(2) {
                    let v = if big_endian { u16::from_be_bytes([b[0], b[1]]) } else { u16::from_le_bytes([b[0], b[1]]) };
                    let (s, pad) = if method_b { (v & 0x0FFF, v >> 12) } else { (v >> 4, v & 0xF) };
                    if pad != 0 {
                        return None;
                    }
                    samples.push(s);
                }
                put_planar(raw, &samples, y, w, ch, px);
                w * ch * 2
            }
            Packing::Dpx10 { big_endian, method_b } => {
                samples.clear();
                let comps = w * ch;
                let words = comps.div_ceil(3);
                for (i, b) in r[..words * 4].chunks_exact(4).enumerate() {
                    let v = if big_endian {
                        u32::from_be_bytes([b[0], b[1], b[2], b[3]])
                    } else {
                        u32::from_le_bytes([b[0], b[1], b[2], b[3]])
                    };
                    let (shifts, pad) = if method_b { ([20, 10, 0], v >> 30) } else { ([22, 12, 2], v & 0x3) };
                    if pad != 0 {
                        return None;
                    }
                    for (k, sh) in shifts.iter().enumerate() {
                        let s = ((v >> sh) & 0x3FF) as u16;
                        if i * 3 + k < comps {
                            samples.push(s);
                        } else if s != 0 {
                            return None; // unused slot in the last word must be empty
                        }
                    }
                }
                put_planar(raw, &samples, y, w, ch, px);
                words * 4
            }
        };
        if r[used..].iter().any(|&b| b != 0) {
            return None; // row padding must be zero to be reproducible
        }
    }
    Some(())
}

fn put_planar(raw: &mut [u8], samples: &[u16], y: usize, w: usize, ch: usize, px: usize) {
    for x in 0..w {
        for c in 0..ch {
            let plane = if ch == 1 { 0 } else { GBR_FROM_RGB[c] };
            let o = (plane * px + y * w + x) * 2;
            raw[o..o + 2].copy_from_slice(&samples[x * ch + c].to_le_bytes());
        }
    }
}

/// Inverse of [`to_raw`]: rebuild the file's pixel bytes from a raw frame.
pub fn from_raw(l: &Layout, raw: &[u8], dst: &mut Vec<u8>) {
    dst.clear();
    dst.resize(l.data_len() as usize, 0);
    let (w, h, ch) = (l.width as usize, l.height as usize, l.channels as usize);
    let row = l.row_bytes as usize;
    let px = w * h;
    let sample = |y: usize, x: usize, c: usize| -> u16 {
        let plane = if ch == 1 { 0 } else { GBR_FROM_RGB[c] };
        let o = (plane * px + y * w + x) * 2;
        u16::from_le_bytes([raw[o], raw[o + 1]])
    };
    for y in 0..h {
        let r = &mut dst[y * row..(y + 1) * row];
        match l.packing {
            Packing::U8 => {
                for x in 0..w {
                    let i = &raw[(y * w + x) * if ch == 1 { 1 } else { 4 }..];
                    let o = &mut r[x * ch..x * ch + ch];
                    match ch {
                        1 => o[0] = i[0],
                        3 => o.copy_from_slice(&[i[2], i[1], i[0]]),
                        _ => o.copy_from_slice(&[i[2], i[1], i[0], i[3]]),
                    }
                }
            }
            Packing::U16 { big_endian } => {
                for x in 0..w {
                    for c in 0..ch {
                        let s = sample(y, x, c);
                        let b = if big_endian { s.to_be_bytes() } else { s.to_le_bytes() };
                        r[(x * ch + c) * 2..(x * ch + c) * 2 + 2].copy_from_slice(&b);
                    }
                }
            }
            Packing::Dpx12 { big_endian, method_b } => {
                for x in 0..w {
                    for c in 0..ch {
                        let s = sample(y, x, c);
                        let v = if method_b { s } else { s << 4 };
                        let b = if big_endian { v.to_be_bytes() } else { v.to_le_bytes() };
                        r[(x * ch + c) * 2..(x * ch + c) * 2 + 2].copy_from_slice(&b);
                    }
                }
            }
            Packing::Dpx10 { big_endian, method_b } => {
                let comps = w * ch;
                let shifts = if method_b { [20, 10, 0] } else { [22, 12, 2] };
                for wi in 0..comps.div_ceil(3) {
                    let mut v = 0u32;
                    for (k, sh) in shifts.iter().enumerate() {
                        let i = wi * 3 + k;
                        if i < comps {
                            v |= u32::from(sample(y, i / ch, i % ch)) << sh;
                        }
                    }
                    let b = if big_endian { v.to_be_bytes() } else { v.to_le_bytes() };
                    r[wi * 4..wi * 4 + 4].copy_from_slice(&b);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Encoding
// ---------------------------------------------------------------------------

/// One frame as recorded in the manifest.
#[derive(Debug, Clone)]
pub struct FrameRecord {
    pub blake3: String,
    pub size: u64,
}

#[derive(Serialize, Deserialize)]
struct SideJson {
    layout: Layout,
    frames: u64,
}

fn ffv1_encode_args(l: &Layout) -> Vec<String> {
    let slices = if l.width as u64 * l.height as u64 >= 1_000_000 { "16" } else { "4" };
    [
        "-hide_banner", "-loglevel", "error", "-nostats",
        "-f", "rawvideo", "-pix_fmt", l.pix_fmt(), "-video_size", &format!("{}x{}", l.width, l.height),
        "-framerate", "24", "-i", "pipe:0",
        "-map", "0:v:0", "-c:v", "ffv1", "-level", "3", "-g", "1", "-coder", "1", "-context", "1",
        "-slices", slices, "-slicecrc", "1", "-fps_mode", "passthrough",
        "-f", "matroska", "pipe:1",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// What the frame-reading thread hands back: the per-frame records and the
/// side table, or the reason the frames can't be stored as a sequence.
type Fed = std::result::Result<(Vec<FrameRecord>, Vec<u8>), String>;

/// Encode `frames` (absolute paths, in order) and write the payload with
/// `out`. Returns `Ok(Err(reason))` when the frames turn out not to be a
/// sequence we can store this way; the caller then stores them one by one.
pub fn encode(
    ffmpeg: &Path,
    frames: &[PathBuf],
    out: &mut dyn Write,
) -> Result<std::result::Result<(Vec<FrameRecord>, u64), String>> {
    // The first frame decides the layout every other frame must share.
    let first = fs::read(&frames[0]).with_context(|| format!("reading {}", frames[0].display()))?;
    let Some(fp) = parse_frame(&first) else {
        return Ok(Err("first frame is not an uncompressed DPX/TIFF layout filmpack can split".into()));
    };
    let layout = fp.layout;
    drop(first);

    let mut child = Command::new(ffmpeg)
        .args(ffv1_encode_args(&layout))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting ffmpeg for FFV1")?;
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let err_thread = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        s
    });

    // Feed frames from a second thread while this one copies ffmpeg's output.
    let paths = frames.to_vec();
    let feeder = std::thread::spawn(move || -> Result<Fed> {
        let mut records = Vec::with_capacity(paths.len());
        let mut side = Vec::new();
        let mut raw = Vec::new();
        for path in &paths {
            let data = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
            let Some(p) = parse_frame(&data) else {
                return Ok(Err(format!("{} is not like the first frame", path.display())));
            };
            if p.layout != layout {
                return Ok(Err(format!("{} has a different size or bit depth from the first frame", path.display())));
            }
            let start = p.data_offset as usize;
            let end = start + layout.data_len() as usize;
            if to_raw(&layout, &data[start..end], &mut raw).is_none() {
                return Ok(Err(format!("{} has non-zero padding bits", path.display())));
            }
            if stdin.write_all(&raw).is_err() {
                return Ok(Err("ffmpeg stopped reading frames".into()));
            }
            side.extend_from_slice(&(start as u32).to_le_bytes());
            side.extend_from_slice(&data[..start]);
            side.extend_from_slice(&((data.len() - end) as u32).to_le_bytes());
            side.extend_from_slice(&data[end..]);
            if side.len() as u64 > MAX_SIDECAR_BYTES {
                return Ok(Err("frame headers are too large for a sequence".into()));
            }
            records.push(FrameRecord { blake3: blake3::hash(&data).to_hex().to_string(), size: data.len() as u64 });
        }
        drop(stdin);
        Ok(Ok((records, side)))
    });

    out.write_all(MAGIC)?;
    let mkv_len = io::copy(&mut stdout, out)?;
    let fed = feeder.join().map_err(|_| anyhow::anyhow!("frame reader panicked"))?;
    let status = child.wait()?;
    let ff_err = err_thread.join().unwrap_or_default();
    let (records, side) = match fed? {
        Ok(v) => v,
        Err(why) => return Ok(Err(why)),
    };
    if !status.success() {
        return Ok(Err(format!("ffmpeg FFV1 encode failed: {}", ff_err.trim())));
    }

    let json = serde_json::to_vec(&SideJson { layout, frames: records.len() as u64 })?;
    let mut table = Vec::with_capacity(json.len() + side.len() + 4);
    table.extend_from_slice(&(json.len() as u32).to_le_bytes());
    table.extend_from_slice(&json);
    table.extend_from_slice(&side);
    let env = zstd::bulk::compress(&table, 19)?;
    out.write_all(&env)?;
    out.write_all(&mkv_len.to_le_bytes())?;
    out.write_all(&(env.len() as u64).to_le_bytes())?;
    out.write_all(END)?;
    let total = 8 + mkv_len + env.len() as u64 + 24;
    Ok(Ok((records, total)))
}

// ---------------------------------------------------------------------------
// Decoding
// ---------------------------------------------------------------------------

/// Decode a sequence payload (`payload` must be positioned at its start and
/// limited to its length) and hand every rebuilt frame, in order, to `sink`
/// as the file's three parts: header, pixel data, trailer.
pub fn decode<R: Read + Seek + Send + 'static>(
    ffmpeg: &Path,
    mut payload: R,
    payload_len: u64,
    mut sink: impl FnMut(usize, &[&[u8]]) -> Result<()>,
) -> Result<usize> {
    ensure!(payload_len >= 32, "sequence payload is truncated");
    let mut magic = [0u8; 8];
    payload.read_exact(&mut magic)?;
    ensure!(&magic == MAGIC, "not a sequence payload");
    payload.seek(SeekFrom::Start(payload_len - 24))?;
    let mut tail = [0u8; 24];
    payload.read_exact(&mut tail)?;
    ensure!(&tail[16..] == END, "sequence payload footer is damaged");
    let mkv_len = u64::from_le_bytes(tail[..8].try_into().unwrap());
    let env_len = u64::from_le_bytes(tail[8..16].try_into().unwrap());
    ensure!(
        mkv_len.checked_add(env_len).and_then(|n| n.checked_add(32)) == Some(payload_len),
        "sequence payload lengths are inconsistent"
    );
    ensure!(env_len <= MAX_SIDECAR_BYTES, "sequence side table is implausibly large");

    payload.seek(SeekFrom::Start(8 + mkv_len))?;
    let mut env = vec![0u8; env_len as usize];
    payload.read_exact(&mut env)?;
    let table = zstd::bulk::decompress(&env, (MAX_SIDECAR_BYTES + (1 << 20)) as usize).context("side table is corrupt")?;
    let mut t = &table[..];
    let json_len = take_u32(&mut t)? as usize;
    ensure!(json_len <= t.len(), "side table is truncated");
    let meta: SideJson = serde_json::from_slice(&t[..json_len]).context("side table JSON")?;
    t = &t[json_len..];
    let l = meta.layout;
    ensure!(l.valid(), "side table describes an invalid frame layout");
    let mut parts: Vec<(&[u8], &[u8])> = Vec::with_capacity(meta.frames as usize);
    for _ in 0..meta.frames {
        let hl = take_u32(&mut t)? as usize;
        ensure!(hl <= t.len(), "side table is truncated");
        let (h, rest) = t.split_at(hl);
        t = rest;
        let tl = take_u32(&mut t)? as usize;
        ensure!(tl <= t.len(), "side table is truncated");
        let (tr, rest) = t.split_at(tl);
        t = rest;
        parts.push((h, tr));
    }

    payload.seek(SeekFrom::Start(8))?;
    let mut child = Command::new(ffmpeg)
        .args([
            "-hide_banner", "-loglevel", "error", "-nostats", "-f", "matroska", "-i", "pipe:0",
            "-map", "0:v:0", "-f", "rawvideo", "-pix_fmt", l.pix_fmt(), "-fps_mode", "passthrough", "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting ffmpeg to decode FFV1")?;
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let err_thread = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        s
    });
    let feeder = std::thread::spawn(move || {
        let _ = io::copy(&mut payload.take(mkv_len), &mut stdin);
    });

    let mut raw = vec![0u8; l.raw_len()];
    let mut pixels = Vec::new();
    let mut r = BufReader::with_capacity(1 << 20, stdout);
    let mut n = 0;
    let result = (|| -> Result<()> {
        loop {
            match read_full(&mut r, &mut raw)? {
                0 => break,
                k if k < raw.len() => bail!("FFV1 stream ended inside a frame"),
                _ => {}
            }
            ensure!(n < parts.len(), "FFV1 stream has more frames than the side table");
            from_raw(&l, &raw, &mut pixels);
            let (h, tr) = parts[n];
            sink(n, &[h, &pixels, tr])?;
            n += 1;
        }
        Ok(())
    })();
    drop(r);
    let _ = feeder.join();
    let status = child.wait()?;
    let ff_err = err_thread.join().unwrap_or_default();
    result?;
    ensure!(status.success(), "ffmpeg FFV1 decode failed: {}", ff_err.trim());
    ensure!(n == parts.len(), "FFV1 stream has {n} frames, side table has {}", parts.len());
    Ok(n)
}

fn take_u32(t: &mut &[u8]) -> Result<u32> {
    ensure!(t.len() >= 4, "side table is truncated");
    let v = u32::from_le_bytes(t[..4].try_into().unwrap());
    *t = &t[4..];
    Ok(v)
}

fn read_full(r: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut got = 0;
    while got < buf.len() {
        match r.read(&mut buf[got..]) {
            Ok(0) => break,
            Ok(k) => got += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(got)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(l: Layout, data: &[u8]) {
        let mut raw = Vec::new();
        to_raw(&l, data, &mut raw).expect("convertible");
        assert_eq!(raw.len(), l.raw_len());
        let mut back = Vec::new();
        from_raw(&l, &raw, &mut back);
        assert_eq!(back, data, "{l:?}");
    }

    fn pseudo(n: usize, seed: u32) -> Vec<u8> {
        let mut x = seed.wrapping_mul(2654435761) | 1;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x as u8
            })
            .collect()
    }

    #[test]
    fn names_group_into_sequences() {
        let rels = [
            "scan/A/reel1.0003.dpx", "scan/A/reel1.0001.dpx", "scan/A/reel1.0002.DPX",
            "scan/A/reel1.cdl", "scan/B/reel1.0001.dpx", "scan/B/other_0001.tif", "scan/B/other_0002.tif",
            "lone_0001.dpx", "v2/clip.mov",
        ];
        let seqs = find_sequences(&rels);
        assert_eq!(seqs, vec![vec![1, 2, 0], vec![5, 6]]);
        assert_eq!(split_frame_name("a/b/shot_v001.0042.dpx"), Some(("a/b/shot_v001.".into(), 42, "dpx".into())));
        assert_eq!(split_frame_name("a/0007.tiff"), Some(("a/".into(), 7, "tiff".into())));
        assert_eq!(split_frame_name("a/plate.dpx"), None);
    }

    #[test]
    fn dpx10_conversions_are_exact_inverses() {
        for (w, ch, method_b, be) in [(7u32, 3u8, false, true), (5, 4, false, false), (9, 1, true, true), (4, 3, true, false)] {
            let comps = (w * u32::from(ch)) as usize;
            let words = comps.div_ceil(3);
            let l = Layout {
                width: w, height: 3, channels: ch,
                packing: Packing::Dpx10 { big_endian: be, method_b },
                row_bytes: (words * 4) as u64,
            };
            // Build valid words: random 10-bit samples, zero padding and unused slots.
            let mut data = Vec::new();
            let mut s = pseudo(comps * 3 * 2, w + u32::from(ch)).into_iter();
            for _ in 0..3 {
                for wi in 0..words {
                    let mut v = 0u32;
                    for (k, sh) in (if method_b { [20, 10, 0] } else { [22, 12, 2] }).iter().enumerate() {
                        if wi * 3 + k < comps {
                            let sample = (u32::from(s.next().unwrap()) << 2 | u32::from(s.next().unwrap()) & 3) & 0x3FF;
                            v |= sample << sh;
                        }
                    }
                    data.extend_from_slice(&if be { v.to_be_bytes() } else { v.to_le_bytes() });
                }
            }
            roundtrip(l, &data);
        }
    }

    #[test]
    fn other_packings_are_exact_inverses() {
        // 8-bit RGB with DPX row padding (5*3 = 15 -> 16 bytes per row).
        let mut d8 = Vec::new();
        for y in 0..4u8 {
            d8.extend(pseudo(15, u32::from(y)));
            d8.push(0);
        }
        roundtrip(Layout { width: 5, height: 4, channels: 3, packing: Packing::U8, row_bytes: 16 }, &d8);
        roundtrip(Layout { width: 3, height: 2, channels: 4, packing: Packing::U8, row_bytes: 12 }, &pseudo(24, 9));
        roundtrip(Layout { width: 6, height: 2, channels: 1, packing: Packing::U8, row_bytes: 6 }, &pseudo(12, 2));
        for be in [true, false] {
            roundtrip(Layout { width: 3, height: 2, channels: 3, packing: Packing::U16 { big_endian: be }, row_bytes: 18 }, &pseudo(36, 4));
            roundtrip(Layout { width: 2, height: 2, channels: 4, packing: Packing::U16 { big_endian: be }, row_bytes: 16 }, &pseudo(32, 5));
        }
        // 12-bit method A: low four bits must be zero.
        let d12: Vec<u8> = pseudo(36, 7)
            .chunks(2)
            .flat_map(|b| (u16::from_be_bytes([b[0], b[1]]) & 0xFFF0).to_be_bytes())
            .collect();
        roundtrip(Layout { width: 3, height: 2, channels: 3, packing: Packing::Dpx12 { big_endian: true, method_b: false }, row_bytes: 18 }, &d12);
    }

    #[test]
    fn nonzero_padding_is_refused_not_lost() {
        let l = Layout { width: 1, height: 1, channels: 3, packing: Packing::Dpx10 { big_endian: true, method_b: false }, row_bytes: 4 };
        let mut raw = Vec::new();
        assert!(to_raw(&l, &[0, 0, 0, 1], &mut raw).is_none(), "a set padding bit can't be stored in FFV1");
        let l8 = Layout { width: 1, height: 1, channels: 3, packing: Packing::U8, row_bytes: 4 };
        assert!(to_raw(&l8, &[1, 2, 3, 9], &mut raw).is_none(), "non-zero row padding");
    }
}

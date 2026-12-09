//! Bit-exact WAV / BWF / RF64 / AIFF compression with WavPack.
//!
//! The file is split into three parts:
//!
//! - header: every byte before the first sample (RIFF, `fmt `, `bext`,
//!   `iXML`, JUNK, ... and the `data` chunk header);
//! - samples: whole sample frames, compressed losslessly by WavPack;
//! - trailer: every byte after the last whole frame (chunks after `data`,
//!   pad bytes, partial frames, garbage from a crashed recorder).
//!
//! Header and trailer go into WavPack's own "wrapper" metadata, exactly as
//! the `wavpack` CLI stores them, so the payload is a standard `.wv` stream
//! that stock `wvunpack` can also restore.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::ptr;

use anyhow::{Context, Result, bail, ensure};

use crate::format::IO_BUF;

/// Header/trailer larger than this are not wrapped (WavPack metadata limit
/// is ~32 MiB; real files are far below this).
const MAX_WRAPPER: u64 = 16 << 20;
const FRAMES_PER_CALL: usize = 4096;

// ---------------------------------------------------------------------------
// FFI (subset of vendor/wavpack/include/wavpack.h, v5.6.0)
// ---------------------------------------------------------------------------

#[repr(C)]
struct WavpackContext {
    _private: [u8; 0],
}

#[repr(C)]
#[derive(Default)]
struct WavpackConfig {
    bitrate: f32,
    shaping_weight: f32,
    bits_per_sample: c_int,
    bytes_per_sample: c_int,
    qmode: c_int,
    flags: c_int,
    xmode: c_int,
    num_channels: c_int,
    float_norm_exp: c_int,
    block_samples: i32,
    extra_flags: i32,
    sample_rate: i32,
    channel_mask: i32,
    md5_checksum: [u8; 16],
    md5_read: u8,
    num_tag_strings: c_int,
    tag_strings: usize, // char ** (unused)
}

#[repr(C)]
struct WavpackStreamReader64 {
    read_bytes: unsafe extern "C" fn(*mut c_void, *mut c_void, i32) -> i32,
    write_bytes: unsafe extern "C" fn(*mut c_void, *mut c_void, i32) -> i32,
    get_pos: unsafe extern "C" fn(*mut c_void) -> i64,
    set_pos_abs: unsafe extern "C" fn(*mut c_void, i64) -> c_int,
    set_pos_rel: unsafe extern "C" fn(*mut c_void, i64, c_int) -> c_int,
    push_back_byte: unsafe extern "C" fn(*mut c_void, c_int) -> c_int,
    get_length: unsafe extern "C" fn(*mut c_void) -> i64,
    can_seek: unsafe extern "C" fn(*mut c_void) -> c_int,
    truncate_here: unsafe extern "C" fn(*mut c_void) -> c_int,
    close: unsafe extern "C" fn(*mut c_void) -> c_int,
}

type BlockOutput = unsafe extern "C" fn(*mut c_void, *mut c_void, i32) -> c_int;

const CONFIG_HIGH_FLAG: c_int = 0x800;
const QMODE_BIG_ENDIAN: c_int = 0x1;
const QMODE_SIGNED_BYTES: c_int = 0x2;
const OPEN_WRAPPER: c_int = 0x4;
const OPEN_ALT_TYPES: c_int = 0x400;
const MODE_FLOAT: c_int = 0x8;
const WP_FORMAT_WAV: u8 = 0;
const WP_FORMAT_AIF: u8 = 5;

unsafe extern "C" {
    fn WavpackOpenFileOutput(blockout: BlockOutput, wv_id: *mut c_void, wvc_id: *mut c_void) -> *mut WavpackContext;
    fn WavpackSetFileInformation(wpc: *mut WavpackContext, ext: *mut c_char, format: u8);
    fn WavpackSetConfiguration64(wpc: *mut WavpackContext, cfg: *mut WavpackConfig, total: i64, chan_ids: *const u8) -> c_int;
    fn WavpackAddWrapper(wpc: *mut WavpackContext, data: *mut c_void, bcount: u32) -> c_int;
    fn WavpackPackInit(wpc: *mut WavpackContext) -> c_int;
    fn WavpackPackSamples(wpc: *mut WavpackContext, buf: *mut i32, count: u32) -> c_int;
    fn WavpackFlushSamples(wpc: *mut WavpackContext) -> c_int;
    fn WavpackGetErrorMessage(wpc: *mut WavpackContext) -> *mut c_char;
    fn WavpackCloseFile(wpc: *mut WavpackContext) -> *mut WavpackContext;

    fn WavpackOpenFileInputEx64(reader: *mut WavpackStreamReader64, wv_id: *mut c_void, wvc_id: *mut c_void, error: *mut c_char, flags: c_int, norm_offset: c_int) -> *mut WavpackContext;
    fn WavpackGetWrapperBytes(wpc: *mut WavpackContext) -> u32;
    fn WavpackGetWrapperData(wpc: *mut WavpackContext) -> *mut u8;
    fn WavpackFreeWrapper(wpc: *mut WavpackContext);
    fn WavpackSeekTrailingWrapper(wpc: *mut WavpackContext);
    fn WavpackUnpackSamples(wpc: *mut WavpackContext, buf: *mut i32, samples: u32) -> u32;
    fn WavpackGetNumSamples64(wpc: *mut WavpackContext) -> i64;
    fn WavpackGetNumErrors(wpc: *mut WavpackContext) -> c_int;
    fn WavpackGetNumChannels(wpc: *mut WavpackContext) -> c_int;
    fn WavpackGetBytesPerSample(wpc: *mut WavpackContext) -> c_int;
    fn WavpackGetQualifyMode(wpc: *mut WavpackContext) -> c_int;
    fn WavpackGetMode(wpc: *mut WavpackContext) -> c_int;
}

/// Owns a WavpackContext and closes it on drop.
struct Ctx(*mut WavpackContext);
impl Drop for Ctx {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { WavpackCloseFile(self.0) };
        }
    }
}
impl Ctx {
    fn err(&self, what: &str) -> anyhow::Error {
        let msg = unsafe {
            let p = WavpackGetErrorMessage(self.0);
            if p.is_null() { String::new() } else { CStr::from_ptr(p).to_string_lossy().into_owned() }
        };
        anyhow::anyhow!("WavPack {what} failed: {msg}")
    }
}

// ---------------------------------------------------------------------------
// Layout parsing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct AudioLayout {
    /// Bytes before the first sample.
    pub header_len: u64,
    /// Whole sample frames available in the file.
    pub frames: u64,
    pub channels: u16,
    pub bytes_per_sample: u16,
    pub float: bool,
    pub big_endian: bool,
    /// 8-bit samples are signed (AIFF) rather than unsigned (WAV).
    pub signed_8bit: bool,
    pub sample_rate: u32,
    pub channel_mask: u32,
    pub aiff: bool,
}

fn rd<const N: usize>(r: &mut impl Read) -> io::Result<[u8; N]> {
    let mut b = [0u8; N];
    r.read_exact(&mut b)?;
    Ok(b)
}

/// Parse a WAV/BWF/RF64/BW64 or AIFF/AIFC file far enough to locate the
/// sample data. Returns `Ok(None)` for files this codec doesn't handle.
pub fn parse_layout(path: &Path) -> Result<Option<AudioLayout>> {
    let mut f = BufReader::new(File::open(path)?);
    let file_len = f.get_ref().metadata()?.len();
    if file_len < 12 {
        return Ok(None);
    }
    let magic = rd::<4>(&mut f)?;
    let _size = rd::<4>(&mut f)?;
    let form = rd::<4>(&mut f)?;
    match (&magic, &form) {
        (b"RIFF" | b"RF64" | b"BW64", b"WAVE") => parse_wav(&mut f, file_len),
        (b"FORM", b"AIFF" | b"AIFC") => parse_aiff(&mut f, file_len, &form == b"AIFC"),
        _ => Ok(None),
    }
}

fn parse_wav(f: &mut BufReader<File>, file_len: u64) -> Result<Option<AudioLayout>> {
    let mut pos = 12u64;
    let mut fmt: Option<(u16, u16, u32, u16, u16, u32, u16)> = None; // tag, ch, rate, align, bits, mask, subtag
    let mut ds64_data: Option<u64> = None;
    loop {
        if pos + 8 > file_len || pos > MAX_WRAPPER {
            return Ok(None);
        }
        let id = rd::<4>(f)?;
        let size32 = u32::from_le_bytes(rd::<4>(f)?);
        pos += 8;
        match &id {
            b"fmt " => {
                ensure!(size32 >= 16, "short fmt chunk");
                let mut b = vec![0u8; size32 as usize];
                f.read_exact(&mut b)?;
                let u16_at = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
                let u32_at = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
                let tag = u16_at(0);
                let (mask, sub) = if tag == 0xFFFE && b.len() >= 26 { (u32_at(20), u16_at(24)) } else { (0, tag) };
                fmt = Some((tag, u16_at(2), u32_at(4), u16_at(12), u16_at(14), mask, sub));
                if size32 % 2 == 1 {
                    rd::<1>(f)?;
                }
                pos += size32 as u64 + (size32 as u64 & 1);
            }
            b"ds64" => {
                ensure!(size32 >= 24, "short ds64 chunk");
                let mut b = vec![0u8; size32 as usize];
                f.read_exact(&mut b)?;
                ds64_data = Some(u64::from_le_bytes(b[8..16].try_into().unwrap()));
                pos += size32 as u64 + (size32 as u64 & 1);
            }
            b"data" => {
                let Some((_tag, ch, rate, align, bits, mask, sub)) = fmt else { return Ok(None) };
                let data_size = if size32 == u32::MAX { ds64_data.unwrap_or(u64::MAX) } else { size32 as u64 };
                let float = sub == 3;
                if !(sub == 1 || sub == 3) || ch == 0 || ch > 1024 {
                    return Ok(None);
                }
                let bps = align / ch;
                if bps == 0 || bps > 4 || bps * ch != align || bits as u32 > bps as u32 * 8 || (float && bps != 4) {
                    return Ok(None);
                }
                let avail = data_size.min(file_len - pos);
                return Ok(Some(AudioLayout {
                    header_len: pos,
                    frames: avail / align as u64,
                    channels: ch,
                    bytes_per_sample: bps,
                    float,
                    big_endian: false,
                    signed_8bit: false,
                    sample_rate: rate,
                    channel_mask: mask,
                    aiff: false,
                }));
            }
            _ => {
                let skip = size32 as u64 + (size32 as u64 & 1);
                f.seek_relative(skip as i64)?;
                pos += skip;
            }
        }
    }
}

fn parse_aiff(f: &mut BufReader<File>, file_len: u64, aifc: bool) -> Result<Option<AudioLayout>> {
    let mut pos = 12u64;
    let mut comm: Option<(u16, u16, u32, bool, bool)> = None; // ch, bits, rate, float, big_endian
    loop {
        if pos + 8 > file_len || pos > MAX_WRAPPER {
            return Ok(None);
        }
        let id = rd::<4>(f)?;
        let size = u32::from_be_bytes(rd::<4>(f)?) as u64;
        pos += 8;
        match &id {
            b"COMM" => {
                ensure!(size >= 18, "short COMM chunk");
                let mut b = vec![0u8; size as usize];
                f.read_exact(&mut b)?;
                let ch = u16::from_be_bytes([b[0], b[1]]);
                let bits = u16::from_be_bytes([b[6], b[7]]);
                let rate = ext80_to_u32(&b[8..18]);
                let (float, be) = if aifc && b.len() >= 22 {
                    match &b[18..22] {
                        b"NONE" | b"twos" => (false, true),
                        b"sowt" => (false, false),
                        b"fl32" | b"FL32" => (true, true),
                        _ => return Ok(None),
                    }
                } else {
                    (false, true)
                };
                comm = Some((ch, bits, rate, float, be));
                if size % 2 == 1 {
                    rd::<1>(f)?;
                }
                pos += size + (size & 1);
            }
            b"SSND" => {
                let Some((ch, bits, rate, float, be)) = comm else { return Ok(None) };
                let offset = u32::from_be_bytes(rd::<4>(f)?) as u64;
                let _block = rd::<4>(f)?;
                let bps = bits.div_ceil(8);
                if ch == 0 || ch > 1024 || bps == 0 || bps > 4 || (float && bps != 4) || offset > MAX_WRAPPER {
                    return Ok(None);
                }
                let start = pos + 8 + offset;
                if start > file_len || size < 8 + offset {
                    return Ok(None);
                }
                let avail = (size - 8 - offset).min(file_len - start);
                return Ok(Some(AudioLayout {
                    header_len: start,
                    frames: avail / (bps as u64 * ch as u64),
                    channels: ch,
                    bytes_per_sample: bps,
                    float,
                    big_endian: be,
                    signed_8bit: true,
                    sample_rate: rate,
                    channel_mask: 0,
                    aiff: true,
                }));
            }
            _ => {
                let skip = size + (size & 1);
                f.seek_relative(skip as i64)?;
                pos += skip;
            }
        }
    }
}

/// 80-bit IEEE extended (AIFF sample rate) to an integer.
fn ext80_to_u32(b: &[u8]) -> u32 {
    let exp = (((b[0] & 0x7f) as i32) << 8 | b[1] as i32) - 16383;
    let mant = u64::from_be_bytes(b[2..10].try_into().unwrap());
    if !(0..=31).contains(&exp) { 0 } else { (mant >> (63 - exp)) as u32 }
}

// ---------------------------------------------------------------------------
// Sample conversion
// ---------------------------------------------------------------------------

fn bytes_to_samples(src: &[u8], bps: usize, be: bool, signed8: bool, out: &mut Vec<i32>) {
    out.clear();
    for s in src.chunks_exact(bps) {
        let v = match (bps, be) {
            (1, _) => if signed8 { s[0] as i8 as i32 } else { s[0] as i32 - 128 },
            (2, false) => i16::from_le_bytes([s[0], s[1]]) as i32,
            (2, true) => i16::from_be_bytes([s[0], s[1]]) as i32,
            (3, false) => (i32::from_le_bytes([0, s[0], s[1], s[2]])) >> 8,
            (3, true) => (i32::from_be_bytes([s[0], s[1], s[2], 0])) >> 8,
            (4, false) => i32::from_le_bytes([s[0], s[1], s[2], s[3]]),
            (4, true) => i32::from_be_bytes([s[0], s[1], s[2], s[3]]),
            _ => unreachable!(),
        };
        out.push(v);
    }
}

fn samples_to_bytes(src: &[i32], bps: usize, be: bool, signed8: bool, out: &mut Vec<u8>) {
    out.clear();
    for &v in src {
        match (bps, be) {
            (1, _) => out.push(if signed8 { v as i8 as u8 } else { (v + 128) as u8 }),
            (2, false) => out.extend_from_slice(&(v as i16).to_le_bytes()),
            (2, true) => out.extend_from_slice(&(v as i16).to_be_bytes()),
            (3, false) => out.extend_from_slice(&v.to_le_bytes()[..3]),
            (3, true) => out.extend_from_slice(&v.to_be_bytes()[1..]),
            (4, false) => out.extend_from_slice(&v.to_le_bytes()),
            (4, true) => out.extend_from_slice(&v.to_be_bytes()),
            _ => unreachable!(),
        }
    }
}

// ---------------------------------------------------------------------------
// Encode
// ---------------------------------------------------------------------------

struct BlockSink<'a> {
    out: &'a mut dyn Write,
    error: Option<io::Error>,
}

unsafe extern "C" fn block_out(id: *mut c_void, data: *mut c_void, bcount: i32) -> c_int {
    let sink = unsafe { &mut *(id as *mut BlockSink) };
    if sink.error.is_some() || bcount < 0 {
        return 0;
    }
    let buf = unsafe { std::slice::from_raw_parts(data as *const u8, bcount as usize) };
    match sink.out.write_all(buf) {
        Ok(()) => 1,
        Err(e) => {
            sink.error = Some(e);
            0
        }
    }
}

/// Compress `path` (already parsed into `layout`) as a WavPack stream into `out`.
pub fn encode(path: &Path, layout: &AudioLayout, out: &mut dyn Write) -> Result<()> {
    let file_len = std::fs::metadata(path)?.len();
    let mut f = BufReader::with_capacity(IO_BUF, File::open(path)?);
    let frame_bytes = layout.bytes_per_sample as u64 * layout.channels as u64;
    let data_end = layout.header_len + layout.frames * frame_bytes;
    let trailer_len = file_len - data_end;
    ensure!(layout.header_len <= MAX_WRAPPER && trailer_len <= MAX_WRAPPER, "header/trailer too large to wrap");

    let mut header = vec![0u8; layout.header_len as usize];
    f.read_exact(&mut header)?;

    let mut sink = BlockSink { out, error: None };
    let ctx = Ctx(unsafe {
        WavpackOpenFileOutput(block_out, &mut sink as *mut BlockSink as *mut c_void, ptr::null_mut())
    });
    ensure!(!ctx.0.is_null(), "WavPack: cannot create encoder");

    let mut cfg = WavpackConfig {
        bytes_per_sample: layout.bytes_per_sample as c_int,
        bits_per_sample: layout.bytes_per_sample as c_int * 8,
        num_channels: layout.channels as c_int,
        sample_rate: layout.sample_rate.max(1) as i32,
        channel_mask: layout.channel_mask as i32,
        flags: CONFIG_HIGH_FLAG,
        float_norm_exp: if layout.float { 127 } else { 0 },
        qmode: (if layout.big_endian { QMODE_BIG_ENDIAN } else { 0 })
            | (if layout.signed_8bit && layout.bytes_per_sample == 1 { QMODE_SIGNED_BYTES } else { 0 }),
        ..Default::default()
    };
    let (ext, fmt) = if layout.aiff { (c"aif", WP_FORMAT_AIF) } else { (c"wav", WP_FORMAT_WAV) };
    unsafe {
        WavpackSetFileInformation(ctx.0, ext.as_ptr() as *mut c_char, fmt);
        if WavpackSetConfiguration64(ctx.0, &mut cfg, layout.frames as i64, ptr::null()) == 0 {
            return Err(ctx.err("configuration"));
        }
        if !header.is_empty() && WavpackAddWrapper(ctx.0, header.as_mut_ptr() as *mut c_void, header.len() as u32) == 0 {
            return Err(ctx.err("header wrapper"));
        }
        if WavpackPackInit(ctx.0) == 0 {
            return Err(ctx.err("init"));
        }
    }
    drop(header);

    let mut raw = vec![0u8; FRAMES_PER_CALL * frame_bytes as usize];
    let mut samples = Vec::with_capacity(FRAMES_PER_CALL * layout.channels as usize);
    let mut left = layout.frames;
    while left > 0 {
        let n = left.min(FRAMES_PER_CALL as u64) as usize;
        let chunk = &mut raw[..n * frame_bytes as usize];
        f.read_exact(chunk).context("reading samples")?;
        bytes_to_samples(chunk, layout.bytes_per_sample as usize, layout.big_endian, layout.signed_8bit, &mut samples);
        if unsafe { WavpackPackSamples(ctx.0, samples.as_mut_ptr(), n as u32) } == 0 {
            return Err(sink.error.take().map(Into::into).unwrap_or_else(|| ctx.err("pack")));
        }
        left -= n as u64;
    }
    unsafe {
        if WavpackFlushSamples(ctx.0) == 0 {
            return Err(sink.error.take().map(Into::into).unwrap_or_else(|| ctx.err("flush")));
        }
    }
    let mut trailer = Vec::with_capacity(trailer_len as usize);
    f.read_to_end(&mut trailer)?;
    ensure!(trailer.len() as u64 == trailer_len, "file changed while being packed");
    if !trailer.is_empty() {
        unsafe {
            if WavpackAddWrapper(ctx.0, trailer.as_mut_ptr() as *mut c_void, trailer.len() as u32) == 0
                || WavpackFlushSamples(ctx.0) == 0
            {
                return Err(sink.error.take().map(Into::into).unwrap_or_else(|| ctx.err("trailer")));
            }
        }
    }
    drop(ctx);
    if let Some(e) = sink.error {
        return Err(e.into());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Decode
// ---------------------------------------------------------------------------

struct ReaderCtx<R> {
    inner: R,
    len: u64,
    pushback: Vec<u8>,
}

unsafe fn rctx<'a, R>(id: *mut c_void) -> &'a mut ReaderCtx<R> {
    unsafe { &mut *(id as *mut ReaderCtx<R>) }
}

unsafe extern "C" fn r_read<R: Read + Seek>(id: *mut c_void, data: *mut c_void, bcount: i32) -> i32 {
    let c = unsafe { rctx::<R>(id) };
    if bcount <= 0 {
        return 0;
    }
    let buf = unsafe { std::slice::from_raw_parts_mut(data as *mut u8, bcount as usize) };
    let mut n = 0;
    while n < buf.len() {
        if let Some(b) = c.pushback.pop() {
            buf[n] = b;
            n += 1;
            continue;
        }
        match c.inner.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    n as i32
}
unsafe extern "C" fn r_write(_: *mut c_void, _: *mut c_void, _: i32) -> i32 {
    0
}
unsafe extern "C" fn r_get_pos<R: Read + Seek>(id: *mut c_void) -> i64 {
    let c = unsafe { rctx::<R>(id) };
    match c.inner.stream_position() {
        Ok(p) => p as i64 - c.pushback.len() as i64,
        Err(_) => -1,
    }
}
unsafe extern "C" fn r_set_abs<R: Read + Seek>(id: *mut c_void, pos: i64) -> c_int {
    let c = unsafe { rctx::<R>(id) };
    c.pushback.clear();
    if pos < 0 { return -1; }
    if c.inner.seek(SeekFrom::Start(pos as u64)).is_ok() { 0 } else { -1 }
}
unsafe extern "C" fn r_set_rel<R: Read + Seek>(id: *mut c_void, delta: i64, mode: c_int) -> c_int {
    let base = match mode {
        0 => 0,
        1 => unsafe { r_get_pos::<R>(id) },
        2 => unsafe { rctx::<R>(id) }.len as i64,
        _ => return -1,
    };
    unsafe { r_set_abs::<R>(id, base + delta) }
}
unsafe extern "C" fn r_push<R>(id: *mut c_void, c: c_int) -> c_int {
    unsafe { rctx::<R>(id) }.pushback.push(c as u8);
    c
}
unsafe extern "C" fn r_len<R>(id: *mut c_void) -> i64 {
    unsafe { rctx::<R>(id) }.len as i64
}
unsafe extern "C" fn r_can_seek(_: *mut c_void) -> c_int {
    1
}
unsafe extern "C" fn r_noop(_: *mut c_void) -> c_int {
    0
}

/// Decode a WavPack payload (seekable, `len` bytes) back to the original file bytes.
pub fn decode<R: Read + Seek>(src: R, len: u64, out: &mut dyn Write) -> Result<()> {
    let mut rc = ReaderCtx { inner: src, len, pushback: Vec::new() };
    let mut reader = WavpackStreamReader64 {
        read_bytes: r_read::<R>,
        write_bytes: r_write,
        get_pos: r_get_pos::<R>,
        set_pos_abs: r_set_abs::<R>,
        set_pos_rel: r_set_rel::<R>,
        push_back_byte: r_push::<R>,
        get_length: r_len::<R>,
        can_seek: r_can_seek,
        truncate_here: r_noop,
        close: r_noop,
    };
    let mut errbuf = [0 as c_char; 128];
    let ctx = Ctx(unsafe {
        WavpackOpenFileInputEx64(
            &mut reader,
            &mut rc as *mut ReaderCtx<R> as *mut c_void,
            ptr::null_mut(),
            errbuf.as_mut_ptr(),
            OPEN_WRAPPER | OPEN_ALT_TYPES,
            0,
        )
    });
    if ctx.0.is_null() {
        let msg = unsafe { CStr::from_ptr(errbuf.as_ptr()) }.to_string_lossy().into_owned();
        bail!("WavPack open failed: {msg}");
    }

    let write_wrapper = |out: &mut dyn Write| -> Result<()> {
        unsafe {
            let n = WavpackGetWrapperBytes(ctx.0) as usize;
            let p = WavpackGetWrapperData(ctx.0);
            if n > 0 && !p.is_null() {
                out.write_all(std::slice::from_raw_parts(p, n))?;
            }
            WavpackFreeWrapper(ctx.0);
        }
        Ok(())
    };
    write_wrapper(out)?;

    let (ch, bps, qmode, mode, total) = unsafe {
        (
            WavpackGetNumChannels(ctx.0) as usize,
            WavpackGetBytesPerSample(ctx.0) as usize,
            WavpackGetQualifyMode(ctx.0),
            WavpackGetMode(ctx.0),
            WavpackGetNumSamples64(ctx.0),
        )
    };
    ensure!(ch > 0 && (1..=4).contains(&bps), "unsupported WavPack stream");
    ensure!(mode & MODE_FLOAT == 0 || bps == 4, "unsupported float layout");
    let be = qmode & QMODE_BIG_ENDIAN != 0;
    let signed8 = qmode & QMODE_SIGNED_BYTES != 0;

    let mut samples = vec![0i32; FRAMES_PER_CALL * ch];
    let mut bytes = Vec::with_capacity(FRAMES_PER_CALL * ch * bps);
    let mut done: i64 = 0;
    loop {
        let n = unsafe { WavpackUnpackSamples(ctx.0, samples.as_mut_ptr(), FRAMES_PER_CALL as u32) } as usize;
        if n == 0 {
            break;
        }
        samples_to_bytes(&samples[..n * ch], bps, be, signed8, &mut bytes);
        out.write_all(&bytes)?;
        done += n as i64;
    }
    ensure!(unsafe { WavpackGetNumErrors(ctx.0) } == 0, "WavPack reported CRC errors");
    ensure!(total < 0 || done == total, "WavPack stream ended early ({done} of {total} frames)");
    // The trailer normally arrives with the final block while unpacking;
    // only seek for it if it hasn't (seeking again would read it twice).
    unsafe {
        if WavpackGetWrapperBytes(ctx.0) == 0 {
            WavpackSeekTrailingWrapper(ctx.0);
        }
    }
    write_wrapper(out)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_conversion_roundtrips_all_widths() {
        let cases: &[(usize, bool, bool)] = &[
            (1, false, false), (1, false, true), (2, false, false), (2, true, false),
            (3, false, false), (3, true, false), (4, false, false), (4, true, false),
        ];
        let data: Vec<u8> = (0..=255u8).cycle().take(4 * 3 * 64).collect();
        for &(bps, be, s8) in cases {
            let mut s = Vec::new();
            let mut b = Vec::new();
            bytes_to_samples(&data, bps, be, s8, &mut s);
            samples_to_bytes(&s, bps, be, s8, &mut b);
            assert_eq!(b, data, "bps={bps} be={be} s8={s8}");
        }
    }

    #[test]
    fn ext80_rates() {
        // 48000 Hz and 44100 Hz as 80-bit extended floats.
        assert_eq!(ext80_to_u32(&[0x40, 0x0E, 0xBB, 0x80, 0, 0, 0, 0, 0, 0]), 48000);
        assert_eq!(ext80_to_u32(&[0x40, 0x0E, 0xAC, 0x44, 0, 0, 0, 0, 0, 0]), 44100);
    }
}

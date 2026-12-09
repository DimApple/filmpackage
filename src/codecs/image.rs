//! Bit-exact still-image compression.
//!
//! * JPEG -> Lepton (Microsoft's lossless JPEG recompressor, ~20% smaller,
//!   restores the identical .jpg file).
//! * Uncompressed TIFF / BMP -> the pixel bytes are coded as lossless
//!   JPEG-XL; every other byte of the file (headers, tags, ICC profiles,
//!   other IFDs, row padding is required to be zero) is kept verbatim.
//!
//! Stills are handled in memory; files above [`MAX_IMAGE_BYTES`] fall back
//! to streaming Zstd so memory stays bounded.

use std::io::{BufRead, Cursor, Read, Write};

use anyhow::{Result, bail, ensure};
use lepton_jpeg::{DEFAULT_THREAD_POOL, EnabledFeatures};

pub const MAX_IMAGE_BYTES: u64 = 512 << 20;
const PIX_MAGIC: &[u8; 4] = b"FPIX";

// ---------------------------------------------------------------------------
// JPEG (Lepton)
// ---------------------------------------------------------------------------

pub fn encode_jpeg(data: &[u8], out: &mut dyn Write) -> Result<()> {
    let mut lep = Cursor::new(Vec::with_capacity(data.len()));
    lepton_jpeg::encode_lepton(
        &mut Cursor::new(data),
        &mut lep,
        &EnabledFeatures::compat_lepton_vector_write(),
        &DEFAULT_THREAD_POOL,
    )
    .map_err(|e| anyhow::anyhow!("lepton encode: {e}"))?;
    out.write_all(lep.get_ref())?;
    Ok(())
}

pub fn decode_jpeg(src: &mut dyn BufRead, out: &mut dyn Write) -> Result<()> {
    let mut w = WriteAdapter(out);
    lepton_jpeg::decode_lepton(
        &mut BufReadAdapter(src),
        &mut w,
        &EnabledFeatures::compat_lepton_vector_read(),
        &DEFAULT_THREAD_POOL,
    )
    .map_err(|e| anyhow::anyhow!("lepton decode: {e}"))?;
    Ok(())
}

// lepton's generics want Sized types; these forward to trait objects.
struct WriteAdapter<'a>(&'a mut dyn Write);
impl Write for WriteAdapter<'_> {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.write(b)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}
struct BufReadAdapter<'a>(&'a mut dyn BufRead);
impl Read for BufReadAdapter<'_> {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(b)
    }
}
impl BufRead for BufReadAdapter<'_> {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        self.0.fill_buf()
    }
    fn consume(&mut self, n: usize) {
        self.0.consume(n)
    }
}

// ---------------------------------------------------------------------------
// Uncompressed raster (TIFF / BMP) -> JPEG-XL
// ---------------------------------------------------------------------------

/// Where the pixels sit in the file and how they're laid out.
#[derive(Debug, Clone, PartialEq)]
pub struct Raster {
    pub offset: usize,
    pub width: u32,
    pub height: u32,
    pub channels: u8,
    /// 1 or 2 bytes per sample.
    pub bytes: u8,
    /// 16-bit samples are big-endian in the file.
    pub big_endian: bool,
    /// Zero bytes at the end of every row (BMP 4-byte alignment).
    pub row_pad: u32,
}

impl Raster {
    fn row_bytes(&self) -> usize {
        self.width as usize * self.channels as usize * self.bytes as usize
    }
    pub fn byte_len(&self) -> usize {
        (self.row_bytes() + self.row_pad as usize) * self.height as usize
    }
}

/// Find the raster in an uncompressed TIFF or BMP. `None` = not handled.
pub fn find_raster(d: &[u8]) -> Option<Raster> {
    if d.len() >= 8 && (&d[..4] == b"II*\0" || &d[..4] == b"MM\0*") {
        parse_tiff(d)
    } else if d.len() >= 54 && &d[..2] == b"BM" {
        parse_bmp(d)
    } else {
        None
    }
}

fn parse_tiff(d: &[u8]) -> Option<Raster> {
    let be = d[0] == b'M';
    let u16_at = |i: usize| -> Option<u16> {
        let b: [u8; 2] = d.get(i..i + 2)?.try_into().ok()?;
        Some(if be { u16::from_be_bytes(b) } else { u16::from_le_bytes(b) })
    };
    let u32_at = |i: usize| -> Option<u32> {
        let b: [u8; 4] = d.get(i..i + 4)?.try_into().ok()?;
        Some(if be { u32::from_be_bytes(b) } else { u32::from_le_bytes(b) })
    };
    let ifd = u32_at(4)? as usize;
    let n = u16_at(ifd)? as usize;
    // Read all values of a SHORT/LONG tag.
    let values = |e: usize| -> Option<Vec<u32>> {
        let typ = u16_at(e + 2)?;
        let cnt = u32_at(e + 4)? as usize;
        let size = match typ { 3 => 2, 4 => 4, _ => return None };
        if cnt == 0 || cnt > 1 << 20 { return None; }
        let base = if cnt * size <= 4 { e + 8 } else { u32_at(e + 8)? as usize };
        (0..cnt)
            .map(|i| if size == 2 { u16_at(base + i * 2).map(u32::from) } else { u32_at(base + i * 4) })
            .collect()
    };
    let (mut w, mut h, mut bits, mut comp, mut spp, mut planar, mut fmt) = (None, None, None, 1, 1, 1, 1);
    let (mut offs, mut counts) = (None, None);
    for i in 0..n {
        let e = ifd + 2 + i * 12;
        let tag = u16_at(e)?;
        match tag {
            256 => w = values(e)?.first().copied(),
            257 => h = values(e)?.first().copied(),
            258 => bits = Some(values(e)?),
            259 => comp = *values(e)?.first()?,
            273 => offs = Some(values(e)?),
            277 => spp = *values(e)?.first()?,
            279 => counts = Some(values(e)?),
            284 => planar = *values(e)?.first()?,
            322..=325 => return None, // tiled
            339 => fmt = *values(e)?.first()?,
            _ => {}
        }
    }
    let (w, h, bits, offs, counts) = (w?, h?, bits?, offs?, counts?);
    if comp != 1 || planar != 1 || fmt != 1 || !(1..=4).contains(&spp) || offs.len() != counts.len() {
        return None;
    }
    let b0 = *bits.first()?;
    if !(b0 == 8 || b0 == 16) || bits.iter().any(|&b| b != b0) {
        return None;
    }
    // Strips must be one contiguous run, in order.
    for i in 1..offs.len() {
        if offs[i] != offs[i - 1].checked_add(counts[i - 1])? {
            return None;
        }
    }
    let r = Raster {
        offset: offs[0] as usize,
        width: w,
        height: h,
        channels: spp as u8,
        bytes: (b0 / 8) as u8,
        big_endian: be,
        row_pad: 0,
    };
    let total: u64 = counts.iter().map(|&c| c as u64).sum();
    (total == r.byte_len() as u64 && r.offset + r.byte_len() <= d.len() && r.byte_len() > 0).then_some(r)
}

fn parse_bmp(d: &[u8]) -> Option<Raster> {
    let u16_at = |i: usize| u16::from_le_bytes([d[i], d[i + 1]]);
    let u32_at = |i: usize| u32::from_le_bytes(d[i..i + 4].try_into().unwrap());
    let off = u32_at(10) as usize;
    if u32_at(14) < 40 {
        return None;
    }
    let w = u32_at(18) as i32;
    let h = u32_at(22) as i32;
    let bpp = u16_at(28);
    let comp = u32_at(30);
    if w <= 0 || h == 0 || !(comp == 0 || (comp == 3 && bpp == 32)) || !(bpp == 24 || bpp == 32) {
        return None;
    }
    let ch = (bpp / 8) as u8;
    let row = (w as usize * ch as usize).next_multiple_of(4);
    let r = Raster {
        offset: off,
        width: w as u32,
        height: h.unsigned_abs(),
        channels: ch,
        bytes: 1,
        big_endian: false,
        row_pad: (row - w as usize * ch as usize) as u32,
    };
    if off + r.byte_len() > d.len() {
        return None;
    }
    // Non-zero padding can't be reproduced from pixels alone.
    if r.row_pad > 0 {
        let rb = r.row_bytes();
        for y in 0..r.height as usize {
            let s = off + y * (rb + r.row_pad as usize) + rb;
            if d[s..s + r.row_pad as usize].iter().any(|&b| b != 0) {
                return None;
            }
        }
    }
    Some(r)
}

/// Payload: "FPIX" | u32 env_len | zstd(env) | JPEG-XL codestream,
/// env = raster layout + prefix bytes + suffix bytes.
pub fn encode_raster(d: &[u8], r: &Raster, out: &mut dyn Write) -> Result<()> {
    use zune_core::bit_depth::BitDepth;
    use zune_core::colorspace::ColorSpace;
    use zune_core::options::EncoderOptions;

    let rb = r.row_bytes();
    let stride = rb + r.row_pad as usize;
    let mut pixels = Vec::with_capacity(rb * r.height as usize);
    for y in 0..r.height as usize {
        let row = &d[r.offset + y * stride..r.offset + y * stride + rb];
        if r.bytes == 2 {
            // Encoder takes native-endian u16 samples.
            for s in row.chunks_exact(2) {
                let v = if r.big_endian { u16::from_be_bytes([s[0], s[1]]) } else { u16::from_le_bytes([s[0], s[1]]) };
                pixels.extend_from_slice(&v.to_ne_bytes());
            }
        } else {
            pixels.extend_from_slice(row);
        }
    }
    let cs = match r.channels {
        1 => ColorSpace::Luma,
        2 => ColorSpace::LumaA,
        3 => ColorSpace::RGB,
        4 => ColorSpace::RGBA,
        _ => bail!("unsupported channel count"),
    };
    let depth = if r.bytes == 2 { BitDepth::Sixteen } else { BitDepth::Eight };
    let threads = std::thread::available_parallelism().map(|n| n.get().min(255) as u8).unwrap_or(1);
    let opts = EncoderOptions::new(r.width as usize, r.height as usize, cs, depth).set_num_threads(threads);
    let mut jxl = Vec::new();
    zune_jpegxl::JxlSimpleEncoder::new(&pixels, opts)
        .encode(&mut jxl)
        .map_err(|e| anyhow::anyhow!("jpeg-xl encode: {e:?}"))?;

    let mut env = Vec::new();
    for v in [r.width, r.height, r.row_pad] {
        env.extend_from_slice(&v.to_le_bytes());
    }
    env.extend_from_slice(&[r.channels, r.bytes, r.big_endian as u8]);
    let prefix = &d[..r.offset];
    let suffix = &d[r.offset + r.byte_len()..];
    env.extend_from_slice(&(prefix.len() as u64).to_le_bytes());
    env.extend_from_slice(prefix);
    env.extend_from_slice(&(suffix.len() as u64).to_le_bytes());
    env.extend_from_slice(suffix);
    let env = zstd::encode_all(&env[..], 19)?;

    out.write_all(PIX_MAGIC)?;
    out.write_all(&(env.len() as u32).to_le_bytes())?;
    out.write_all(&env)?;
    out.write_all(&jxl)?;
    Ok(())
}

pub fn decode_raster(src: &mut dyn Read, out: &mut dyn Write) -> Result<()> {
    let mut hdr = [0u8; 8];
    src.read_exact(&mut hdr)?;
    ensure!(&hdr[..4] == PIX_MAGIC, "bad image payload");
    let env_len = u32::from_le_bytes(hdr[4..8].try_into().unwrap()) as u64;
    ensure!(env_len <= MAX_IMAGE_BYTES, "bad image payload");
    let mut envz = vec![0u8; env_len as usize];
    src.read_exact(&mut envz)?;
    let mut env = Vec::new();
    zstd::stream::read::Decoder::new(&envz[..])?.take(MAX_IMAGE_BYTES).read_to_end(&mut env)?;

    let mut c = Cursor::new(&env[..]);
    let mut u32r = || -> Result<u32> { let mut b = [0u8; 4]; c.read_exact(&mut b)?; Ok(u32::from_le_bytes(b)) };
    let (w, h, pad) = (u32r()?, u32r()?, u32r()?);
    let mut b3 = [0u8; 3];
    c.read_exact(&mut b3)?;
    let (ch, bytes, be) = (b3[0] as usize, b3[1] as usize, b3[2] != 0);
    let take_blob = |c: &mut Cursor<&[u8]>| -> Result<Vec<u8>> {
        let mut b = [0u8; 8];
        c.read_exact(&mut b)?;
        let n = u64::from_le_bytes(b);
        ensure!(n <= MAX_IMAGE_BYTES, "bad image payload");
        let mut v = vec![0u8; n as usize];
        c.read_exact(&mut v)?;
        Ok(v)
    };
    let prefix = take_blob(&mut c)?;
    let suffix = take_blob(&mut c)?;

    let image = jxl_oxide::JxlImage::builder().read(src).map_err(|e| anyhow::anyhow!("jpeg-xl decode: {e}"))?;
    ensure!(image.width() == w && image.height() == h, "jpeg-xl size mismatch");
    let render = image.render_frame(0).map_err(|e| anyhow::anyhow!("jpeg-xl render: {e}"))?;
    let mut stream = render.stream();
    ensure!(stream.channels() as usize == ch, "jpeg-xl channel mismatch");
    let n = w as usize * h as usize * ch;

    out.write_all(&prefix)?;
    let rb = w as usize * ch * bytes;
    let zeros = vec![0u8; pad as usize];
    if bytes == 2 {
        let mut buf = vec![0u16; n];
        ensure!(stream.write_to_buffer(&mut buf) == n, "jpeg-xl short decode");
        let mut row = Vec::with_capacity(rb);
        for r in buf.chunks_exact(w as usize * ch) {
            row.clear();
            for &v in r {
                row.extend_from_slice(&if be { v.to_be_bytes() } else { v.to_le_bytes() });
            }
            out.write_all(&row)?;
            out.write_all(&zeros)?;
        }
    } else {
        let mut buf = vec![0u8; n];
        ensure!(stream.write_to_buffer(&mut buf) == n, "jpeg-xl short decode");
        for r in buf.chunks_exact(rb) {
            out.write_all(r)?;
            out.write_all(&zeros)?;
        }
    }
    out.write_all(&suffix)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gradient(w: u32, h: u32, ch: u8, bytes: u8, be: bool) -> Vec<u8> {
        let mut v = Vec::new();
        for y in 0..h {
            for x in 0..w {
                for c in 0..ch as u32 {
                    let val = (x * 37 + y * 11 + c * 1000 + (x ^ y)) as u16;
                    if bytes == 2 {
                        v.extend_from_slice(&if be { val.to_be_bytes() } else { val.to_le_bytes() })
                    } else {
                        v.push(val as u8)
                    }
                }
            }
        }
        v
    }

    #[test]
    fn raster_roundtrip_8_and_16_bit() {
        for (ch, bytes, be) in [(1, 1, false), (3, 1, false), (4, 1, false), (3, 2, false), (3, 2, true), (1, 2, true), (2, 2, false)] {
            let (w, h) = (37, 23);
            let mut file = b"HEADER-BYTES".to_vec();
            let r = Raster { offset: file.len(), width: w, height: h, channels: ch, bytes, big_endian: be, row_pad: 0 };
            file.extend(gradient(w, h, ch, bytes, be));
            file.extend_from_slice(b"TRAILER");
            let mut payload = Vec::new();
            encode_raster(&file, &r, &mut payload).unwrap();
            let mut back = Vec::new();
            decode_raster(&mut &payload[..], &mut back).unwrap();
            assert_eq!(back, file, "ch={ch} bytes={bytes} be={be}");
        }
    }
}

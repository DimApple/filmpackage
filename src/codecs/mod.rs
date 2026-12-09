//! Specialised lossless codecs (Milestone 2). Every one of them is checked
//! by decoding right after encoding during `pack`; if the result is not
//! bit-identical, or not smaller, the file is stored with Zstd/raw instead.

pub mod audio;
pub mod image;
pub mod sparse;

use std::fs::File;
use std::io::{BufReader, Read, Write};
use std::path::Path;

use anyhow::{Result, bail, ensure};

use crate::format::{IO_BUF, MediaKind, SliceReader, StoredCodec};

/// The codec to try first for a lossless file.
pub fn preferred(path: &Path, kind: MediaKind) -> StoredCodec {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    match (kind, ext.as_str()) {
        (MediaKind::Audio, _) => StoredCodec::WavPack,
        (MediaKind::Still, "jpg" | "jpeg") => StoredCodec::Lepton,
        (MediaKind::Still, "tif" | "tiff" | "bmp") => StoredCodec::JpegXl,
        _ => StoredCodec::Zstd,
    }
}

/// Encode `path` with a specialised codec. `Ok(false)` means "this file
/// isn't a fit" (e.g. compressed TIFF) and nothing was written.
pub fn encode(codec: StoredCodec, path: &Path, out: &mut dyn Write) -> Result<bool> {
    match codec {
        StoredCodec::WavPack => match audio::parse_layout(path)? {
            Some(layout) => audio::encode(path, &layout, out).map(|_| true),
            None => Ok(false),
        },
        StoredCodec::Lepton | StoredCodec::JpegXl => {
            if std::fs::metadata(path)?.len() > image::MAX_IMAGE_BYTES {
                return Ok(false);
            }
            let data = std::fs::read(path)?;
            if codec == StoredCodec::Lepton {
                image::encode_jpeg(&data, out).map(|_| true)
            } else {
                match image::find_raster(&data) {
                    Some(r) => image::encode_raster(&data, &r, out).map(|_| true),
                    None => Ok(false),
                }
            }
        }
        StoredCodec::Sparse => {
            let mut f = BufReader::with_capacity(IO_BUF, File::open(path)?);
            sparse::encode(&mut f, out).map(|_| true)
        }
        other => bail!("{other:?} is not a specialised codec"),
    }
}

/// Decode a specialised payload located at `[offset, offset+len)` in `archive`.
pub fn decode(codec: StoredCodec, archive: &Path, offset: u64, len: u64, out: &mut dyn Write) -> Result<()> {
    let slice = SliceReader::open(archive, offset, len)?;
    match codec {
        StoredCodec::WavPack => audio::decode(slice, len, out),
        StoredCodec::Lepton => image::decode_jpeg(&mut BufReader::with_capacity(IO_BUF, slice), out),
        StoredCodec::JpegXl => {
            ensure!(len <= image::MAX_IMAGE_BYTES * 2, "image payload too large");
            let mut buf = Vec::with_capacity(len as usize);
            BufReader::new(slice).read_to_end(&mut buf)?;
            image::decode_raster(&mut &buf[..], out)
        }
        StoredCodec::Sparse => sparse::decode(&mut BufReader::with_capacity(IO_BUF, slice), out),
        other => bail!("{other:?} is not a specialised codec"),
    }
}

//! `.film` v1 binary container: header, footer, manifest types and the
//! low-level reader/writer.
//!
//! Layout (all integers little-endian):
//!
//! ```text
//! [HEADER 24B] [PAYLOAD STREAM ...] [MANIFEST (zstd JSON)] [FOOTER 40B]
//! ```
//!
//! The header is written as a placeholder first and patched once the
//! manifest position is known, so packing is a single forward pass over the
//! payload data.

use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

pub const MAGIC: &[u8; 8] = b"FLMARC01";
pub const END_MAGIC: &[u8; 8] = b"ENDFLM01";
pub const FORMAT_VERSION: u16 = 1;
pub const HEADER_LEN: u64 = 24;
pub const FOOTER_LEN: u64 = 40;

pub const FLAG_SHIP_MODE: u16 = 1 << 0;
pub const FLAG_HAS_PARITY: u16 = 1 << 1;

/// Hard cap on the decompressed manifest, so a hostile archive can't make
/// `inspect` allocate unbounded memory.
const MAX_MANIFEST_BYTES: u64 = 1 << 30;

/// Buffer size used for all streaming I/O.
pub const IO_BUF: usize = 1 << 20;

// ---------------------------------------------------------------------------
// Header / footer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub version: u16,
    pub flags: u16,
    pub manifest_offset: u64,
    pub manifest_len: u32,
}

impl Header {
    pub fn to_bytes(&self) -> [u8; HEADER_LEN as usize] {
        let mut b = [0u8; HEADER_LEN as usize];
        b[0..8].copy_from_slice(MAGIC);
        b[8..10].copy_from_slice(&self.version.to_le_bytes());
        b[10..12].copy_from_slice(&self.flags.to_le_bytes());
        b[12..20].copy_from_slice(&self.manifest_offset.to_le_bytes());
        b[20..24].copy_from_slice(&self.manifest_len.to_le_bytes());
        b
    }

    pub fn from_bytes(b: &[u8; HEADER_LEN as usize]) -> Result<Self> {
        ensure!(&b[0..8] == MAGIC, "not a .film archive (bad header magic)");
        let version = u16::from_le_bytes([b[8], b[9]]);
        ensure!(
            version == FORMAT_VERSION,
            "unsupported .film version {version} (this build reads v{FORMAT_VERSION})"
        );
        Ok(Header {
            version,
            flags: u16::from_le_bytes([b[10], b[11]]),
            manifest_offset: u64::from_le_bytes(b[12..20].try_into().unwrap()),
            manifest_len: u32::from_le_bytes(b[20..24].try_into().unwrap()),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Footer {
    /// BLAKE3 of the *compressed* manifest bytes exactly as stored.
    pub manifest_blake3: [u8; 32],
}

impl Footer {
    pub fn to_bytes(&self) -> [u8; FOOTER_LEN as usize] {
        let mut b = [0u8; FOOTER_LEN as usize];
        b[0..32].copy_from_slice(&self.manifest_blake3);
        b[32..40].copy_from_slice(END_MAGIC);
        b
    }

    pub fn from_bytes(b: &[u8; FOOTER_LEN as usize]) -> Result<Self> {
        ensure!(
            &b[32..40] == END_MAGIC,
            "archive is truncated or damaged (bad footer magic)"
        );
        Ok(Footer {
            manifest_blake3: b[0..32].try_into().unwrap(),
        })
    }
}

// ---------------------------------------------------------------------------
// Manifest
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum ArchiveMode {
    /// 100% bit-exact lossless.
    Vault,
    /// Proxy-first: video becomes HEVC proxies, everything else lossless.
    Ship,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Doc,
    Audio,
    Still,
    Video,
    CameraRaw,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoredCodec {
    /// Bytes stored untouched.
    Raw,
    /// Zstandard frame of the original bytes.
    Zstd,
    /// Lossy HEVC `.mov` proxy of the master (ship mode).
    Proxy,
    /// Nothing stored; only hash/size recorded (e.g. no decoder available).
    ManifestOnly,
    /// Standard WavPack stream with the RIFF/AIFF header+trailer wrapped in it.
    #[serde(rename = "wavpack")]
    WavPack,
    /// Lepton-recompressed JPEG.
    Lepton,
    /// Uncompressed TIFF/BMP: lossless JPEG-XL pixels + verbatim file bytes.
    #[serde(rename = "jpegxl")]
    JpegXl,
    /// Zero-block-collapsed raw bytes.
    Sparse,
    /// One frame of a numbered DPX/TIFF sequence; the payload (shared by the
    /// whole sequence) is an FFV1 stream plus per-frame header sidecars.
    #[serde(rename = "ffv1seq")]
    Ffv1Seq,
}

impl StoredCodec {
    /// True if unpacking reproduces the original bytes.
    pub fn is_lossless(self) -> bool {
        !matches!(self, StoredCodec::Proxy | StoredCodec::ManifestOnly)
    }

    /// Codecs decoded by `crate::codecs` (need seekable access to the payload).
    pub fn is_specialised(self) -> bool {
        matches!(self, StoredCodec::WavPack | StoredCodec::Lepton | StoredCodec::JpegXl | StoredCodec::Sparse)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProxyMeta {
    /// Relative path of the master clip this proxy stands in for.
    pub master_path: String,
    /// Relative path the proxy is written to on unpack.
    pub proxy_path: String,
    pub timecode: Option<String>,
    pub reel_name: Option<String>,
    /// Frame rate as a rational string, e.g. `24000/1001`.
    pub fps: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub video_codec: String,
    pub encoder: String,
    /// File name of a LUT burned into the proxy, if any.
    pub lut: Option<String>,
    /// What decoded the master, when it wasn't ffmpeg itself
    /// (e.g. `braw-bridge 0.3.0, SDK pipeline cuda`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decoder: Option<String>,
    /// Number of frames in the master, when known; the proxy must match it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frames: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileEntry {
    /// POSIX-style relative path (`/` separators).
    pub relative_path: String,
    pub kind: MediaKind,
    pub codec: StoredCodec,
    pub original_size: u64,
    /// Hex BLAKE3 of the original file.
    pub original_blake3: String,
    pub stored_size: u64,
    /// Hex BLAKE3 of the stored payload bytes.
    pub stored_blake3: String,
    /// Absolute byte offset of the payload in the archive.
    pub payload_offset: u64,
    /// Set when this entry shares its payload with an earlier entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dedup_of: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<ProxyMeta>,
    /// Position of this frame inside its sequence payload (`Ffv1Seq` only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq_frame: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    pub format_version: u16,
    pub created_utc: String,
    pub mode: ArchiveMode,
    pub tool: String,
    pub files: Vec<FileEntry>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

// ---------------------------------------------------------------------------
// Path safety
// ---------------------------------------------------------------------------

const WINDOWS_RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Validate an archive-internal path and turn it into a relative `PathBuf`.
///
/// Rejects anything that could escape the destination directory or that
/// means something special on Windows: absolute paths, `..`, `.`, empty
/// components, backslashes, drive letters / ADS (`:`), NUL bytes and
/// reserved device names.
pub fn sanitize_relative_path(p: &str) -> Result<PathBuf> {
    ensure!(!p.is_empty(), "empty path in archive");
    ensure!(!p.starts_with('/'), "absolute path rejected: {p:?}");
    ensure!(!p.contains('\\'), "backslash in path rejected: {p:?}");
    ensure!(!p.contains(':'), "drive letter / colon in path rejected: {p:?}");
    ensure!(!p.contains('\0'), "NUL byte in path rejected: {p:?}");
    let mut out = PathBuf::new();
    for comp in p.split('/') {
        ensure!(
            !comp.is_empty() && comp != "." && comp != "..",
            "unsafe path component in {p:?}"
        );
        let stem = comp.split('.').next().unwrap_or("").to_ascii_uppercase();
        ensure!(
            !WINDOWS_RESERVED.contains(&stem.trim_end()),
            "reserved Windows device name in path rejected: {p:?}"
        );
        out.push(comp);
    }
    // Belt and braces: the result must be made only of normal components.
    ensure!(
        out.components().all(|c| matches!(c, Component::Normal(_))),
        "unsafe path rejected: {p:?}"
    );
    Ok(out)
}

// ---------------------------------------------------------------------------
// Hashing / counting I/O adapters
// ---------------------------------------------------------------------------

/// Writer adapter that hashes and counts every byte passed through.
pub struct HashWriter<W> {
    pub inner: W,
    hasher: blake3::Hasher,
    count: u64,
}

impl<W: Write> HashWriter<W> {
    pub fn new(inner: W) -> Self {
        HashWriter { inner, hasher: blake3::Hasher::new(), count: 0 }
    }
    pub fn finish(self) -> (W, blake3::Hash, u64) {
        (self.inner, self.hasher.finalize(), self.count)
    }
}

impl<W: Write> Write for HashWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.count += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Reader adapter that hashes and counts every byte read.
pub struct HashReader<R> {
    inner: R,
    hasher: blake3::Hasher,
    count: u64,
}

impl<R: Read> HashReader<R> {
    pub fn new(inner: R) -> Self {
        HashReader { inner, hasher: blake3::Hasher::new(), count: 0 }
    }
    /// Hash and count of everything read so far.
    pub fn peek(&self) -> (blake3::Hash, u64) {
        (self.hasher.finalize(), self.count)
    }
    pub fn finish(self) -> (blake3::Hash, u64) {
        self.peek()
    }
}

impl<R: Read> Read for HashReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hasher.update(&buf[..n]);
        self.count += n as u64;
        Ok(n)
    }
}

/// Stream a file through BLAKE3 in constant memory.
pub fn hash_file(path: &Path) -> Result<(blake3::Hash, u64)> {
    let f = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut r = HashReader::new(BufReader::with_capacity(IO_BUF, f));
    io::copy(&mut r, &mut io::sink()).with_context(|| format!("reading {}", path.display()))?;
    Ok(r.finish())
}

// ---------------------------------------------------------------------------
// Writer
// ---------------------------------------------------------------------------

/// Sequential archive writer. Payloads are appended with [`ArchiveWriter::out`];
/// [`ArchiveWriter::rewind_to`] discards the tail (used for dedup hits and
/// raw fallbacks).
pub struct ArchiveWriter {
    out: BufWriter<File>,
    pos: u64,
    flags: u16,
}

impl ArchiveWriter {
    pub fn new(file: File, flags: u16) -> Result<Self> {
        let mut out = BufWriter::with_capacity(IO_BUF, file);
        let placeholder = Header { version: FORMAT_VERSION, flags, manifest_offset: 0, manifest_len: 0 };
        out.write_all(&placeholder.to_bytes())?;
        Ok(ArchiveWriter { out, pos: HEADER_LEN, flags })
    }

    pub fn position(&self) -> u64 {
        self.pos
    }

    /// Write payload bytes through the returned writer. The caller must
    /// report how many bytes went through with [`ArchiveWriter::advance`].
    pub fn out(&mut self) -> &mut BufWriter<File> {
        &mut self.out
    }

    pub fn advance(&mut self, n: u64) {
        self.pos += n;
    }

    pub fn flush(&mut self) -> Result<()> {
        self.out.flush()?;
        Ok(())
    }

    /// Discard everything written after `offset`.
    pub fn rewind_to(&mut self, offset: u64) -> Result<()> {
        ensure!(offset >= HEADER_LEN && offset <= self.pos, "invalid rewind");
        self.out.seek(SeekFrom::Start(offset))?;
        self.pos = offset;
        Ok(())
    }

    /// Write manifest + footer, patch the header, truncate any discarded
    /// tail and fsync.
    pub fn finish(mut self, manifest: &Manifest) -> Result<File> {
        let json = serde_json::to_vec(manifest)?;
        let compressed = zstd::encode_all(&json[..], 19)?;
        let manifest_len: u32 = compressed
            .len()
            .try_into()
            .context("manifest exceeds 4 GiB")?;
        let manifest_offset = self.pos;
        self.out.write_all(&compressed)?;
        let footer = Footer { manifest_blake3: *blake3::hash(&compressed).as_bytes() };
        self.out.write_all(&footer.to_bytes())?;
        let end = manifest_offset + compressed.len() as u64 + FOOTER_LEN;

        let header = Header { version: FORMAT_VERSION, flags: self.flags, manifest_offset, manifest_len };
        self.out.seek(SeekFrom::Start(0))?;
        self.out.write_all(&header.to_bytes())?;
        self.out.flush()?;
        let file = self.out.into_inner().map_err(|e| e.into_error())?;
        // A rewind may have left stale bytes past the footer.
        file.set_len(end)?;
        file.sync_all()?;
        Ok(file)
    }
}

// ---------------------------------------------------------------------------
// Reader
// ---------------------------------------------------------------------------

/// Read+Seek view of `[start, start+len)` of a file, on its own handle.
pub struct SliceReader {
    file: File,
    start: u64,
    len: u64,
    pos: u64,
}

impl SliceReader {
    pub fn open(path: &Path, start: u64, len: u64) -> Result<Self> {
        let mut file = File::open(path)?;
        let flen = file.metadata()?.len();
        ensure!(start.checked_add(len).is_some_and(|e| e <= flen), "payload out of range");
        file.seek(SeekFrom::Start(start))?;
        Ok(SliceReader { file, start, len, pos: 0 })
    }
}

impl Read for SliceReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = (self.len - self.pos) as usize;
        let n = buf.len().min(left);
        if n == 0 {
            return Ok(0);
        }
        let k = self.file.read(&mut buf[..n])?;
        self.pos += k as u64;
        Ok(k)
    }
}

impl Seek for SliceReader {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let target = match to {
            SeekFrom::Start(p) => p as i128,
            SeekFrom::Current(d) => self.pos as i128 + d as i128,
            SeekFrom::End(d) => self.len as i128 + d as i128,
        };
        if target < 0 || target > self.len as i128 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "seek outside payload"));
        }
        self.pos = target as u64;
        self.file.seek(SeekFrom::Start(self.start + self.pos))?;
        Ok(self.pos)
    }
}

pub struct ArchiveReader {
    pub path: PathBuf,
    file: File,
    pub header: Header,
    pub manifest: Manifest,
    pub file_len: u64,
}

impl ArchiveReader {
    /// Open an archive, validating header, footer, layout and the manifest
    /// BLAKE3 digest before trusting anything in it.
    pub fn open(path: &Path) -> Result<Self> {
        let mut file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
        let file_len = file.metadata()?.len();
        ensure!(
            file_len >= HEADER_LEN + FOOTER_LEN,
            "file too small to be a .film archive"
        );

        let mut hb = [0u8; HEADER_LEN as usize];
        file.read_exact(&mut hb)?;
        let header = Header::from_bytes(&hb)?;

        file.seek(SeekFrom::Start(file_len - FOOTER_LEN))?;
        let mut fb = [0u8; FOOTER_LEN as usize];
        file.read_exact(&mut fb)?;
        let footer = Footer::from_bytes(&fb)?;

        ensure!(
            header.manifest_offset >= HEADER_LEN
                && header.manifest_offset + header.manifest_len as u64 + FOOTER_LEN == file_len,
            "archive layout is inconsistent (truncated, appended to, or damaged)"
        );

        file.seek(SeekFrom::Start(header.manifest_offset))?;
        let mut compressed = vec![0u8; header.manifest_len as usize];
        file.read_exact(&mut compressed)?;
        if blake3::hash(&compressed).as_bytes() != &footer.manifest_blake3 {
            bail!("manifest BLAKE3 mismatch: the archive index is corrupted");
        }

        let mut json = Vec::new();
        zstd::stream::read::Decoder::new(&compressed[..])?
            .take(MAX_MANIFEST_BYTES)
            .read_to_end(&mut json)
            .context("decompressing manifest")?;
        let manifest: Manifest = serde_json::from_slice(&json).context("parsing manifest")?;
        ensure!(
            manifest.format_version == FORMAT_VERSION,
            "manifest format version {} unsupported",
            manifest.format_version
        );

        Ok(ArchiveReader { path: path.to_path_buf(), file, header, manifest, file_len })
    }

    pub fn is_ship(&self) -> bool {
        self.header.flags & FLAG_SHIP_MODE != 0
    }

    /// A bounded reader over one entry's stored payload (random access: a
    /// single seek, nothing else in the archive is read).
    pub fn payload(&mut self, e: &FileEntry) -> Result<io::Take<BufReader<&mut File>>> {
        ensure!(e.codec != StoredCodec::ManifestOnly, "entry has no payload");
        let end = e
            .payload_offset
            .checked_add(e.stored_size)
            .context("payload range overflow")?;
        ensure!(
            e.payload_offset >= HEADER_LEN && end <= self.header.manifest_offset,
            "payload of {:?} lies outside the payload area",
            e.relative_path
        );
        self.file.seek(SeekFrom::Start(e.payload_offset))?;
        Ok(BufReader::with_capacity(IO_BUF, &mut self.file).take(e.stored_size))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_roundtrip() {
        let h = Header { version: 1, flags: FLAG_SHIP_MODE, manifest_offset: 1234567890123, manifest_len: 42 };
        let b = h.to_bytes();
        assert_eq!(b.len(), 24);
        assert_eq!(&b[0..8], b"FLMARC01");
        assert_eq!(Header::from_bytes(&b).unwrap(), h);
    }

    #[test]
    fn header_rejects_bad_magic_and_version() {
        let mut b = Header { version: 1, flags: 0, manifest_offset: 24, manifest_len: 0 }.to_bytes();
        b[8] = 2;
        assert!(Header::from_bytes(&b).is_err());
        b[0] = b'X';
        assert!(Header::from_bytes(&b).is_err());
    }

    #[test]
    fn footer_roundtrip() {
        let f = Footer { manifest_blake3: [7u8; 32] };
        let b = f.to_bytes();
        assert_eq!(b.len(), 40);
        assert_eq!(&b[32..], b"ENDFLM01");
        assert_eq!(Footer::from_bytes(&b).unwrap(), f);
    }

    #[test]
    fn sanitize_accepts_normal_paths() {
        assert_eq!(
            sanitize_relative_path("DAY01/A001/clip.mov").unwrap(),
            PathBuf::from("DAY01").join("A001").join("clip.mov")
        );
        assert!(sanitize_relative_path("notes..txt").is_ok());
        assert!(sanitize_relative_path(".hidden").is_ok());
        assert!(sanitize_relative_path("CONTRACT.pdf").is_ok());
    }

    #[test]
    fn sanitize_rejects_escapes() {
        for bad in [
            "", "/etc/passwd", "../x", "a/../../x", "a/./b", "a//b", "a/", "C:/x", "C:x",
            "a\\..\\b", "file.txt:stream", "nul", "CON.txt", "dir/aux", "LPT1.log", "a\0b",
        ] {
            assert!(sanitize_relative_path(bad).is_err(), "should reject {bad:?}");
        }
    }
}

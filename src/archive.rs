//! High-level operations: pack, unpack, inspect and verify-masters.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use walkdir::WalkDir;

use crate::codecs;
use crate::format::*;
use crate::media::{self, Encoder, ProxySettings, Route};
use crate::sequence;

// ---------------------------------------------------------------------------
// Pack
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct PackOptions {
    pub mode: ArchiveMode,
    pub zstd_level: i32,
    pub lut: Option<PathBuf>,
    pub encoder: Encoder,
    pub force: bool,
    pub quiet: bool,
}

impl Default for PackOptions {
    fn default() -> Self {
        PackOptions {
            mode: ArchiveMode::Vault,
            zstd_level: 9,
            lut: None,
            encoder: Encoder::Cpu,
            force: false,
            quiet: false,
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct PackReport {
    pub files: usize,
    pub unique_payloads: usize,
    pub deduplicated: usize,
    pub original_bytes: u64,
    pub archive_bytes: u64,
    pub warnings: Vec<String>,
}

/// One source file and what we plan to do with it.
struct Planned {
    abs: PathBuf,
    rel: String,
    kind: MediaKind,
    route: Route,
    proxy_rel: Option<String>,
}

/// Result of writing one payload.
#[derive(Clone)]
struct Stored {
    codec: StoredCodec,
    offset: u64,
    stored_size: u64,
    stored_blake3: String,
    first_path: String,
}

#[derive(Hash, PartialEq, Eq)]
enum DedupKey {
    Lossless(String),
    Proxy(String),
}

fn to_posix_rel(root: &Path, p: &Path) -> Result<String> {
    let rel = p.strip_prefix(root)?;
    let mut parts = Vec::new();
    for c in rel.components() {
        match c {
            Component::Normal(s) => parts.push(
                s.to_str()
                    .with_context(|| format!("file name is not valid UTF-8: {}", p.display()))?
                    .to_owned(),
            ),
            _ => bail!("unexpected path component in {}", p.display()),
        }
    }
    let s = parts.join("/");
    // Only archive what we will also agree to unpack.
    sanitize_relative_path(&s).with_context(|| format!("cannot archive {}", p.display()))?;
    Ok(s)
}

pub fn pack(src: &Path, out: &Path, opts: &PackOptions) -> Result<PackReport> {
    ensure!(src.is_dir(), "{} is not a directory", src.display());
    if out.exists() && !opts.force {
        bail!("{} already exists (use --force to overwrite)", out.display());
    }
    let log = |s: &str| {
        if !opts.quiet {
            eprintln!("{s}");
        }
    };

    let proxy_settings = match opts.mode {
        ArchiveMode::Ship => Some(ProxySettings::detect(opts.encoder, opts.lut.clone())?),
        ArchiveMode::Vault => {
            if opts.lut.is_some() {
                log("note: --lut is ignored in vault mode (masters are stored untouched)");
            }
            None
        }
    };

    let out_abs = fs::canonicalize(out.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new(".")))
        .context("output directory does not exist")?
        .join(out.file_name().context("output path has no file name")?);

    // ---- Plan -----------------------------------------------------------
    let mut report = PackReport::default();
    let mut plan = Vec::new();
    for entry in WalkDir::new(src).follow_links(false).sort_by_file_name() {
        let entry = entry?;
        let ft = entry.file_type();
        if ft.is_dir() {
            continue;
        }
        if !ft.is_file() {
            report.warnings.push(format!("skipped non-regular file (symlink/device): {}", entry.path().display()));
            continue;
        }
        if fs::canonicalize(entry.path()).ok().as_deref() == Some(out_abs.as_path()) {
            continue; // never pack the archive into itself
        }
        let rel = to_posix_rel(src, entry.path())?;
        let kind = media::classify(entry.path());
        let mut route = media::route(kind, opts.mode);
        if route == Route::Proxy && kind == MediaKind::CameraRaw {
            let bridge = proxy_settings.as_ref().and_then(|s| s.braw_bridge.as_ref());
            if !(media::is_braw(entry.path()) && bridge.is_some()) {
                route = Route::ManifestOnly;
            }
        }
        plan.push(Planned { abs: entry.path().to_path_buf(), rel, kind, route, proxy_rel: None });
    }

    // Give each proxy a unique output path that collides with nothing else.
    let mut taken: HashSet<String> = plan
        .iter()
        .filter(|p| p.route != Route::Proxy)
        .map(|p| p.rel.to_ascii_lowercase())
        .collect();
    for p in plan.iter_mut().filter(|p| p.route == Route::Proxy) {
        let mut cands = vec![media::proxy_rel_path(&p.rel), format!("{}.mov", p.rel)];
        cands.extend((1..).take(1000).map(|i| format!("{}.proxy{i}.mov", p.rel)));
        let chosen = cands
            .into_iter()
            .find(|c| !taken.contains(&c.to_ascii_lowercase()))
            .context("could not find a free proxy file name")?;
        taken.insert(chosen.to_ascii_lowercase());
        p.proxy_rel = Some(chosen);
    }

    // Numbered DPX/TIFF frames become FFV1 sequences (needs ffmpeg, in both modes).
    let seq_ffmpeg = media::find_tool("ffmpeg");
    let seq_groups: Vec<Vec<usize>> = {
        let rels: Vec<&str> = plan
            .iter()
            .map(|p| if matches!(p.route, Route::Lossless(_)) { p.rel.as_str() } else { "" })
            .collect();
        sequence::find_sequences(&rels)
    };
    if seq_ffmpeg.is_none() && !seq_groups.is_empty() {
        let msg = "ffmpeg not found: image sequences are stored frame by frame instead of as FFV1".to_owned();
        log(&format!("note: {msg}"));
        report.warnings.push(msg);
    }
    let seq_groups = if seq_ffmpeg.is_some() { seq_groups } else { Vec::new() };
    let seq_of: HashMap<usize, usize> = seq_groups
        .iter()
        .enumerate()
        .flat_map(|(g, idxs)| idxs.iter().map(move |&i| (i, g)))
        .collect();
    // 0 = not yet tried, 1 = stored as a sequence, 2 = fell back to per-file.
    let mut seq_state = vec![0u8; seq_groups.len()];

    // ---- Write ----------------------------------------------------------
    let out_dir = out_abs.parent().unwrap();
    let tmp = tempfile::Builder::new()
        .prefix(".filmpack-")
        .suffix(".partial")
        .tempfile_in(out_dir)?;
    let flags = if opts.mode == ArchiveMode::Ship { FLAG_SHIP_MODE } else { 0 };
    let mut w = ArchiveWriter::new(tmp.reopen()?, flags)?;

    let mut dedup: HashMap<DedupKey, Stored> = HashMap::new();
    let mut files = Vec::with_capacity(plan.len());
    let total = plan.len();

    for (i, p) in plan.iter().enumerate() {
        let n = i + 1;
        if let Some(&g) = seq_of.get(&i) {
            if seq_state[g] == 1 {
                continue; // already written with the rest of its sequence
            }
            if seq_state[g] == 0 {
                let group = &seq_groups[g];
                let frames: Vec<PathBuf> = group.iter().map(|&k| plan[k].abs.clone()).collect();
                let label = format!("{} .. {} ({} frames)", plan[group[0]].rel, plan[*group.last().unwrap()].rel, group.len());
                log(&format!("[{n}/{total}] ffv1   {label} ..."));
                match store_sequence(&mut w, tmp.path(), seq_ffmpeg.as_deref().unwrap(), &frames)? {
                    Ok((stored, records)) => {
                        let orig: u64 = records.iter().map(|r| r.size).sum();
                        log(&format!("          -> {} -> {}", human(orig), human(stored.stored_size)));
                        report.original_bytes += orig;
                        dedup.insert(DedupKey::Lossless(format!("seq:{}", stored.stored_blake3)), stored.clone());
                        for (fi, (&k, rec)) in group.iter().zip(&records).enumerate() {
                            files.push(FileEntry {
                                relative_path: plan[k].rel.clone(),
                                kind: plan[k].kind,
                                codec: StoredCodec::Ffv1Seq,
                                original_size: rec.size,
                                original_blake3: rec.blake3.clone(),
                                stored_size: stored.stored_size,
                                stored_blake3: stored.stored_blake3.clone(),
                                payload_offset: stored.offset,
                                dedup_of: None,
                                proxy: None,
                                seq_frame: Some(fi as u32),
                            });
                        }
                        seq_state[g] = 1;
                        continue;
                    }
                    Err(why) => {
                        log(&format!("          note: storing these frames one by one ({why})"));
                        seq_state[g] = 2;
                    }
                }
            }
        }
        let entry = match p.route {
            Route::Lossless(prefer) => {
                let start = w.position();
                let special = match prefer {
                    StoredCodec::Zstd => codecs::preferred(&p.abs, p.kind),
                    other => other,
                };
                let (mut stored, orig_hash, orig_size) = if special.is_specialised() {
                    // Hash first so duplicates skip the (slow) encode entirely.
                    let (h, size) = hash_file(&p.abs)?;
                    let hex = h.to_hex().to_string();
                    if dedup.contains_key(&DedupKey::Lossless(hex.clone())) {
                        (dedup[&DedupKey::Lossless(hex.clone())].clone(), hex, size)
                    } else {
                        match try_specialised(&mut w, tmp.path(), &p.abs, special, &h, size)? {
                            Ok(s) => (s, hex, size),
                            Err(why) => {
                                if !opts.quiet && why != NOT_APPLICABLE {
                                    eprintln!("          note: {} -> zstd ({why})", p.rel);
                                }
                                store_lossless(&mut w, tmp.path(), &p.abs, StoredCodec::Zstd, opts.zstd_level)?
                            }
                        }
                    }
                } else {
                    store_lossless(&mut w, tmp.path(), &p.abs, prefer, opts.zstd_level)?
                };
                let key = DedupKey::Lossless(orig_hash.clone());
                let dedup_of = if let Some(prev) = dedup.get(&key) {
                    if w.position() > start {
                        w.rewind_to(start)?;
                    }
                    stored = prev.clone();
                    report.deduplicated += 1;
                    log(&format!("[{n}/{total}] dedup  {} = {}", p.rel, prev.first_path));
                    Some(prev.first_path.clone())
                } else {
                    stored.first_path = p.rel.clone();
                    dedup.insert(key, stored.clone());
                    log(&format!(
                        "[{n}/{total}] {:<5}  {}  {} -> {}",
                        codec_label(stored.codec),
                        p.rel,
                        human(orig_size),
                        human(stored.stored_size)
                    ));
                    None
                };
                report.original_bytes += orig_size;
                FileEntry {
                    relative_path: p.rel.clone(),
                    kind: p.kind,
                    codec: stored.codec,
                    original_size: orig_size,
                    original_blake3: orig_hash,
                    stored_size: stored.stored_size,
                    stored_blake3: stored.stored_blake3,
                    payload_offset: stored.offset,
                    dedup_of,
                    proxy: None,
                    seq_frame: None,
                }
            }
            Route::Proxy => {
                let settings = proxy_settings.as_ref().unwrap();
                let proxy_rel = p.proxy_rel.clone().unwrap();
                let (h, size) = hash_file(&p.abs)?;
                let orig_hash = h.to_hex().to_string();
                report.original_bytes += size;
                let key = DedupKey::Proxy(orig_hash.clone());

                let mut meta_from_prev = None;
                let result: Result<(Stored, ProxyMeta, Option<String>)> =
                    if let Some(prev) = dedup.get(&key) {
                        report.deduplicated += 1;
                        meta_from_prev = Some(prev.first_path.clone());
                        // Same master bytes: reuse the proxy, but record this clip's own paths.
                        let prev_meta = files
                            .iter()
                            .rev()
                            .find_map(|f: &FileEntry| {
                                f.proxy.as_ref().filter(|_| f.relative_path == prev.first_path)
                            })
                            .cloned()
                            .unwrap();
                        let meta = ProxyMeta {
                            master_path: p.rel.clone(),
                            proxy_path: proxy_rel.clone(),
                            ..prev_meta
                        };
                        Ok((prev.clone(), meta, Some(prev.first_path.clone())))
                    } else {
                        log(&format!("[{n}/{total}] proxy  {} ({}) ...", p.rel, human(size)));
                        encode_and_store_proxy(&mut w, settings, p, &proxy_rel)
                            .map(|(s, m)| (s, m, None))
                    };

                match result {
                    Ok((mut stored, meta, dedup_of)) => {
                        if dedup_of.is_none() {
                            stored.first_path = p.rel.clone();
                            dedup.insert(key, stored.clone());
                            log(&format!(
                                "          -> {} {}  tc={} reel={}",
                                meta.proxy_path,
                                human(stored.stored_size),
                                meta.timecode.as_deref().unwrap_or("-"),
                                meta.reel_name.as_deref().unwrap_or("-")
                            ));
                        } else if let Some(first) = &meta_from_prev {
                            log(&format!("[{n}/{total}] dedup  {} = {first} (proxy reused)", p.rel));
                        }
                        FileEntry {
                            relative_path: p.rel.clone(),
                            kind: p.kind,
                            codec: StoredCodec::Proxy,
                            original_size: size,
                            original_blake3: orig_hash,
                            stored_size: stored.stored_size,
                            stored_blake3: stored.stored_blake3,
                            payload_offset: stored.offset,
                            dedup_of,
                            proxy: Some(meta),
                            seq_frame: None,
                        }
                    }
                    Err(e) => {
                        let msg = format!("{}: proxy failed, stored as manifest-only ({e:#})", p.rel);
                        log(&format!("[{n}/{total}] WARNING {msg}"));
                        report.warnings.push(msg);
                        manifest_only(p, orig_hash, size)
                    }
                }
            }
            Route::ManifestOnly => {
                let (h, size) = hash_file(&p.abs)?;
                report.original_bytes += size;
                let why = if media::is_braw(&p.abs) {
                    "braw-bridge not found (put it next to filmpack or set FILMPACK_BRAW_BRIDGE)"
                } else {
                    "no decoder for this camera format in this build"
                };
                let msg = format!("{}: {why}; only its hash is recorded", p.rel);
                log(&format!("[{n}/{total}] WARNING {msg}"));
                report.warnings.push(msg);
                manifest_only(p, h.to_hex().to_string(), size)
            }
        };
        files.push(entry);
    }

    report.files = files.len();
    report.unique_payloads = dedup.len();
    let manifest = Manifest {
        format_version: FORMAT_VERSION,
        created_utc: utc_now_rfc3339(),
        mode: opts.mode,
        tool: format!("filmpack {}", env!("CARGO_PKG_VERSION")),
        files,
        warnings: report.warnings.clone(),
    };
    let file = w.finish(&manifest)?;
    report.archive_bytes = file.metadata()?.len();
    drop(file);
    set_normal_permissions(tmp.as_file())?;
    tmp.persist(&out_abs).map_err(|e| e.error).context("finalising archive")?;
    Ok(report)
}

fn manifest_only(p: &Planned, hash: String, size: u64) -> FileEntry {
    FileEntry {
        relative_path: p.rel.clone(),
        kind: p.kind,
        codec: StoredCodec::ManifestOnly,
        original_size: size,
        original_blake3: hash,
        stored_size: 0,
        stored_blake3: blake3::hash(b"").to_hex().to_string(),
        payload_offset: 0,
        dedup_of: None,
        proxy: None,
        seq_frame: None,
    }
}

/// Stream a file into the archive. Hashes the original while compressing so
/// every byte is read once; falls back to Raw when Zstd doesn't help.
fn store_lossless(
    w: &mut ArchiveWriter,
    archive_tmp: &Path,
    path: &Path,
    prefer: StoredCodec,
    level: i32,
) -> Result<(Stored, String, u64)> {
    let expected_len = fs::metadata(path)?.len();
    let start = w.position();

    // Returns (hash, size, bytes found in all-zero 64 KiB blocks).
    let write_raw = |w: &mut ArchiveWriter| -> Result<(blake3::Hash, u64, u64)> {
        let f = File::open(path).with_context(|| format!("opening {}", path.display()))?;
        let mut zc = codecs::sparse::ZeroCounter::new(HashReader::new(BufReader::with_capacity(IO_BUF, f)));
        let mut hw = HashWriter::new(w.out());
        zc.copy_to(&mut hw)?;
        let (_, sh, n) = hw.finish();
        let zero = zc.zero_bytes;
        let (oh, on) = zc.inner.finish();
        ensure!(on == n && sh == oh, "internal error: raw copy mismatch");
        w.advance(n);
        Ok((oh, on, zero))
    };

    let (codec, orig_hash, orig_size, stored_hash, stored_size) = match prefer {
        StoredCodec::Raw => {
            let (h, n, zero) = write_raw(w)?;
            let mut res = (StoredCodec::Raw, h, n, h, n);
            if zero >= codecs::sparse::MIN_ZERO_BYTES {
                // Lots of zero blocks (e.g. pre-allocated clip): collapse them.
                w.rewind_to(start)?;
                match try_specialised(w, archive_tmp, path, StoredCodec::Sparse, &h, n)? {
                    Ok(s) => {
                        let sh = blake3::Hash::from_hex(&s.stored_blake3)?;
                        res = (StoredCodec::Sparse, h, n, sh, s.stored_size);
                    }
                    Err(_) => {
                        let (h2, _, _) = write_raw(w)?;
                        ensure!(h2 == h, "{} changed while being packed", path.display());
                    }
                }
            }
            res
        }
        StoredCodec::Zstd => {
            let f = File::open(path).with_context(|| format!("opening {}", path.display()))?;
            let mut r = HashReader::new(BufReader::with_capacity(IO_BUF, f));
            let mut enc = zstd::stream::write::Encoder::new(HashWriter::new(w.out()), level)?;
            enc.include_checksum(true)?;
            enc.long_distance_matching(true)?;
            io::copy(&mut r, &mut enc).with_context(|| format!("reading {}", path.display()))?;
            let (_, sh, sn) = enc.finish()?.finish();
            let (oh, on) = r.finish();
            w.advance(sn);
            if sn >= on {
                // Incompressible (already-compressed media, random data):
                // store raw so the archive never grows a file.
                w.rewind_to(start)?;
                let (h2, n2, _) = write_raw(w)?;
                ensure!(h2 == oh, "{} changed while being packed", path.display());
                (StoredCodec::Raw, h2, n2, h2, n2)
            } else {
                (StoredCodec::Zstd, oh, on, sh, sn)
            }
        }
        other => bail!("not a lossless codec: {other:?}"),
    };
    ensure!(
        orig_size == expected_len && fs::metadata(path)?.len() == expected_len,
        "{} changed size while being packed",
        path.display()
    );
    Ok((
        Stored {
            codec,
            offset: start,
            stored_size,
            stored_blake3: stored_hash.to_hex().to_string(),
            first_path: String::new(),
        },
        orig_hash.to_hex().to_string(),
        orig_size,
    ))
}

const NOT_APPLICABLE: &str = "not applicable";

/// Run codec code, turning a panic inside a third-party decoder/encoder into
/// an ordinary error instead of aborting the whole pack/unpack.
fn catch_codec_panic<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
        .unwrap_or_else(|_| Err(anyhow::anyhow!("codec panicked")))
}

/// Encode with a specialised codec, then immediately decode what was written
/// and compare against the original's BLAKE3. Only a verified, smaller
/// result is kept; otherwise the writer is rewound and the reason returned.
/// Write a whole frame sequence as one FFV1 payload, then decode it straight
/// back out of the archive and check every frame is bit-exact. On any problem
/// the archive is rewound and `Ok(Err(reason))` returned.
fn store_sequence(
    w: &mut ArchiveWriter,
    archive_tmp: &Path,
    ffmpeg: &Path,
    frames: &[PathBuf],
) -> Result<std::result::Result<(Stored, Vec<sequence::FrameRecord>), String>> {
    let start = w.position();
    let mut hw = HashWriter::new(w.out());
    let res = sequence::encode(ffmpeg, frames, &mut hw);
    let (_, sh, sn) = hw.finish();
    w.advance(sn);
    let fail = |w: &mut ArchiveWriter, why: String| -> Result<std::result::Result<(Stored, Vec<sequence::FrameRecord>), String>> {
        w.rewind_to(start)?;
        Ok(Err(why))
    };
    let records = match res {
        Ok(Ok((records, total))) if total == sn => records,
        Ok(Ok(_)) => return fail(w, "internal: payload length mismatch".into()),
        Ok(Err(why)) => return fail(w, why),
        Err(e) => return fail(w, format!("{e:#}")),
    };
    let orig: u64 = records.iter().map(|r| r.size).sum();
    if sn >= orig {
        return fail(w, "no size gain".into());
    }
    w.flush()?;

    let mut bad: Option<usize> = None;
    let slice = SliceReader::open(archive_tmp, start, sn)?;
    let decoded = sequence::decode(ffmpeg, slice, sn, |i, parts| {
        let mut h = blake3::Hasher::new();
        let mut n = 0u64;
        for part in parts {
            h.update(part);
            n += part.len() as u64;
        }
        let rec = &records[i];
        if bad.is_none() && (n != rec.size || h.finalize().to_hex().as_str() != rec.blake3) {
            bad = Some(i);
        }
        Ok(())
    });
    match decoded {
        Err(e) => return fail(w, format!("verify decode failed: {e:#}")),
        Ok(count) if count != records.len() => return fail(w, "verify decode lost frames".into()),
        Ok(_) => {}
    }
    if let Some(i) = bad {
        return fail(w, format!("verify decode: frame {} was not bit-exact", frames[i].display()));
    }
    Ok(Ok((
        Stored {
            codec: StoredCodec::Ffv1Seq,
            offset: start,
            stored_size: sn,
            stored_blake3: sh.to_hex().to_string(),
            first_path: String::new(),
        },
        records,
    )))
}

fn try_specialised(
    w: &mut ArchiveWriter,
    archive_tmp: &Path,
    path: &Path,
    codec: StoredCodec,
    orig_hash: &blake3::Hash,
    orig_size: u64,
) -> Result<std::result::Result<Stored, String>> {
    let start = w.position();
    let mut hw = HashWriter::new(w.out());
    let res = catch_codec_panic(|| codecs::encode(codec, path, &mut hw));
    let (_, sh, sn) = hw.finish();
    w.advance(sn);
    let fail = |w: &mut ArchiveWriter, why: String| -> Result<std::result::Result<Stored, String>> {
        w.rewind_to(start)?;
        Ok(Err(why))
    };
    match res {
        Ok(true) => {}
        Ok(false) => return fail(w, NOT_APPLICABLE.into()),
        Err(e) => return fail(w, format!("{e:#}")),
    }
    if sn >= orig_size {
        return fail(w, "no size gain".into());
    }
    w.flush()?;
    let mut check = HashWriter::new(LimitWriter::new(io::sink(), orig_size.saturating_add(1)));
    let dec = catch_codec_panic(|| codecs::decode(codec, archive_tmp, start, sn, &mut check));
    let (_, dh, dn) = check.finish();
    if let Err(e) = dec {
        return fail(w, format!("verify decode failed: {e:#}"));
    }
    if dn != orig_size || dh != *orig_hash {
        return fail(w, "verify decode was not bit-exact".into());
    }
    Ok(Ok(Stored {
        codec,
        offset: start,
        stored_size: sn,
        stored_blake3: sh.to_hex().to_string(),
        first_path: String::new(),
    }))
}

/// Writer that fails once more than `limit` bytes are written.
pub struct LimitWriter<W> {
    inner: W,
    left: u64,
}
impl<W: Write> LimitWriter<W> {
    pub fn new(inner: W, limit: u64) -> Self {
        LimitWriter { inner, left: limit }
    }
}
impl<W: Write> Write for LimitWriter<W> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        if b.len() as u64 > self.left {
            return Err(io::Error::other("output larger than recorded original size"));
        }
        let n = self.inner.write(b)?;
        self.left -= n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn encode_and_store_proxy(
    w: &mut ArchiveWriter,
    settings: &ProxySettings,
    p: &Planned,
    proxy_rel: &str,
) -> Result<(Stored, ProxyMeta)> {
    let work = tempfile::Builder::new().prefix("filmpack-proxy-").tempdir()?;
    let (proxy_file, meta) = media::make_proxy(settings, &p.abs, &p.rel, proxy_rel, work.path())?;
    let start = w.position();
    let f = File::open(&proxy_file)?;
    let mut r = BufReader::with_capacity(IO_BUF, f);
    let mut hw = HashWriter::new(w.out());
    io::copy(&mut r, &mut hw)?;
    let (_, h, n) = hw.finish();
    w.advance(n);
    Ok((
        Stored {
            codec: StoredCodec::Proxy,
            offset: start,
            stored_size: n,
            stored_blake3: h.to_hex().to_string(),
            first_path: String::new(),
        },
        meta,
    ))
}

// ---------------------------------------------------------------------------
// Unpack
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct UnpackOptions {
    /// Only extract these archive paths (exact file or folder prefix).
    pub only: Vec<String>,
    pub force: bool,
    pub quiet: bool,
}

#[derive(Debug, Default, Clone)]
pub struct UnpackReport {
    pub extracted: usize,
    pub verified_bit_exact: usize,
    pub proxies: usize,
    pub skipped_manifest_only: Vec<String>,
}

fn selected(path: &str, only: &[String]) -> bool {
    only.is_empty()
        || only.iter().any(|o| {
            let o = o.trim_end_matches('/');
            path == o || path.starts_with(&format!("{o}/"))
        })
}

/// Create `rel`'s parent directories under `root`, refusing to walk
/// through symlinks (which could redirect writes outside `root`).
fn safe_create_parents(root: &Path, rel: &Path) -> Result<PathBuf> {
    let mut cur = root.to_path_buf();
    if let Some(parent) = rel.parent() {
        for c in parent.components() {
            cur.push(c);
            match fs::symlink_metadata(&cur) {
                Ok(m) if m.file_type().is_symlink() => {
                    bail!("refusing to write through symlink {}", cur.display())
                }
                Ok(m) if m.is_dir() => {}
                Ok(_) => bail!("{} exists and is not a directory", cur.display()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => fs::create_dir(&cur)?,
                Err(e) => return Err(e.into()),
            }
        }
    }
    Ok(cur)
}

pub fn unpack(archive: &Path, out_dir: &Path, opts: &UnpackOptions) -> Result<UnpackReport> {
    let mut reader = ArchiveReader::open(archive)?;
    fs::create_dir_all(out_dir)?;
    let log = |s: &str| {
        if !opts.quiet {
            eprintln!("{s}");
        }
    };

    let entries: Vec<FileEntry> = reader
        .manifest
        .files
        .iter()
        .filter(|e| selected(&e.relative_path, &opts.only))
        .cloned()
        .collect();
    if !opts.only.is_empty() && entries.is_empty() {
        bail!("no archive entries match {:?}", opts.only);
    }

    let mut report = UnpackReport::default();
    let mut failures = Vec::new();
    let total = entries.len();
    let mut seq_done: HashSet<u64> = HashSet::new();
    for (i, e) in entries.iter().enumerate() {
        let n = i + 1;
        if e.codec == StoredCodec::Ffv1Seq {
            if !seq_done.insert(e.payload_offset) {
                continue;
            }
            let group: Vec<(usize, &FileEntry)> = entries
                .iter()
                .enumerate()
                .filter(|(_, x)| x.codec == StoredCodec::Ffv1Seq && x.payload_offset == e.payload_offset)
                .collect();
            for (k, rel, res) in extract_sequence(&reader, &group, out_dir, opts.force) {
                match res {
                    Ok(()) => {
                        report.extracted += 1;
                        report.verified_bit_exact += 1;
                        log(&format!("[{}/{total}] ok     {rel} (FFV1 frame, BLAKE3 bit-exact)", k + 1));
                    }
                    Err(err) => {
                        log(&format!("[{}/{total}] FAILED {rel}: {err:#}", k + 1));
                        failures.push(format!("{rel}: {err:#}"));
                    }
                }
            }
            continue;
        }
        if e.codec == StoredCodec::ManifestOnly {
            log(&format!("[{n}/{total}] skip   {} (manifest-only, no payload)", e.relative_path));
            report.skipped_manifest_only.push(e.relative_path.clone());
            continue;
        }
        match extract_one(&mut reader, e, out_dir, opts.force) {
            Ok(target) => {
                report.extracted += 1;
                if e.codec.is_lossless() {
                    report.verified_bit_exact += 1;
                    log(&format!("[{n}/{total}] ok     {target} (BLAKE3 bit-exact)"));
                } else {
                    report.proxies += 1;
                    log(&format!("[{n}/{total}] proxy  {target} (stored BLAKE3 ok)"));
                }
            }
            Err(err) => {
                log(&format!("[{n}/{total}] FAILED {}: {err:#}", e.relative_path));
                failures.push(format!("{}: {err:#}", e.relative_path));
            }
        }
    }
    if !failures.is_empty() {
        bail!("{} file(s) failed to extract:\n  {}", failures.len(), failures.join("\n  "));
    }
    Ok(report)
}

fn extract_one(reader: &mut ArchiveReader, e: &FileEntry, out_dir: &Path, force: bool) -> Result<String> {
    let target_rel = match (&e.codec, &e.proxy) {
        (StoredCodec::Proxy, Some(p)) => p.proxy_path.clone(),
        (StoredCodec::Proxy, None) => bail!("proxy entry without proxy metadata"),
        _ => e.relative_path.clone(),
    };
    let rel = sanitize_relative_path(&target_rel)?;
    let parent = safe_create_parents(out_dir, &rel)?;
    let target = out_dir.join(&rel);
    if let Ok(m) = fs::symlink_metadata(&target) {
        ensure!(!m.file_type().is_symlink(), "refusing to overwrite symlink {}", target.display());
        ensure!(force, "{} already exists (use --force to overwrite)", target.display());
    }

    let mut tmp = tempfile::Builder::new().prefix(".filmpack-").tempfile_in(&parent)?;
    let archive_path = reader.path.clone();
    let payload = reader.payload(e)?;
    let mut stored_reader = HashReader::new(payload);
    let mut out = HashWriter::new(BufWriter::with_capacity(IO_BUF, tmp.as_file_mut()));
    // Never write more than original_size + 1 bytes (decompression-bomb guard).
    let limit = e.original_size.saturating_add(1);

    let check_stored = |h: blake3::Hash, n: u64| -> Result<()> {
        ensure!(
            n == e.stored_size && h.to_hex().as_str() == e.stored_blake3,
            "stored payload BLAKE3 mismatch (archive data is damaged)"
        );
        Ok(())
    };

    match e.codec {
        StoredCodec::Raw | StoredCodec::Proxy => {
            io::copy(&mut (&mut stored_reader).take(limit), &mut out)?;
        }
        StoredCodec::Zstd => {
            let mut dec = zstd::stream::read::Decoder::new(&mut stored_reader)?;
            let res = io::copy(&mut (&mut dec).take(limit), &mut out);
            res.context("zstd payload is corrupt")?;
        }
        c if c.is_specialised() => {
            // Check the stored bytes *before* handing them to a decoder.
            io::copy(&mut stored_reader, &mut io::sink())?;
            let (h, n) = stored_reader.peek();
            check_stored(h, n)?;
            let mut lim = LimitWriter::new(&mut out, limit);
            catch_codec_panic(|| codecs::decode(c, &archive_path, e.payload_offset, e.stored_size, &mut lim))?;
        }
        _ => unreachable!(),
    }
    // Hash any stored bytes the decoder didn't consume, so the stored
    // digest always covers exactly `stored_size` bytes.
    io::copy(&mut stored_reader, &mut io::sink())?;
    let (stored_hash, stored_n) = stored_reader.finish();
    let (buf, out_hash, out_n) = out.finish();
    buf.into_inner().map_err(|e| e.into_error())?;

    check_stored(stored_hash, stored_n)?;
    if e.codec.is_lossless() {
        ensure!(
            out_n == e.original_size && out_hash.to_hex().as_str() == e.original_blake3,
            "original BLAKE3 mismatch after extraction"
        );
    } else {
        ensure!(out_n == e.stored_size, "proxy length mismatch");
    }
    set_normal_permissions(tmp.as_file())?;
    tmp.as_file().sync_all()?;
    tmp.persist(&target).map_err(|e| e.error)?;
    Ok(target_rel)
}

/// Restore the selected frames of one FFV1 sequence payload. Decodes the
/// payload once and writes each wanted frame as it comes out.
fn extract_sequence(
    reader: &ArchiveReader,
    group: &[(usize, &FileEntry)],
    out_dir: &Path,
    force: bool,
) -> Vec<(usize, String, Result<()>)> {
    let first = group[0].1;
    let all_fail = |why: String| {
        group
            .iter()
            .map(|(k, e)| (*k, e.relative_path.clone(), Err(anyhow::anyhow!("{why}"))))
            .collect::<Vec<_>>()
    };
    let Some(ffmpeg) = media::find_tool("ffmpeg") else {
        return all_fail("ffmpeg is needed to restore image sequences (install it or put it next to filmpack)".into());
    };

    // Check the stored bytes before decoding anything.
    let stored_ok = (|| -> Result<()> {
        let mut r = HashReader::new(SliceReader::open(&reader.path, first.payload_offset, first.stored_size)?);
        io::copy(&mut r, &mut io::sink())?;
        let (h, n) = r.finish();
        ensure!(
            n == first.stored_size && h.to_hex().as_str() == first.stored_blake3,
            "stored payload BLAKE3 mismatch (archive data is damaged)"
        );
        Ok(())
    })();
    if let Err(e) = stored_ok {
        return all_fail(format!("{e:#}"));
    }

    // Where each wanted frame goes.
    let mut results: Vec<(usize, String, Option<Result<()>>)> = Vec::new();
    let mut by_frame: HashMap<u32, (usize, PathBuf, PathBuf)> = HashMap::new();
    for (slot, (k, e)) in group.iter().enumerate() {
        results.push((*k, e.relative_path.clone(), None));
        let prep = (|| -> Result<(PathBuf, PathBuf)> {
            let idx = e.seq_frame.context("sequence entry without a frame index")?;
            ensure!(!by_frame.contains_key(&idx), "two entries claim frame {idx}");
            let rel = sanitize_relative_path(&e.relative_path)?;
            let parent = safe_create_parents(out_dir, &rel)?;
            let target = out_dir.join(&rel);
            if let Ok(m) = fs::symlink_metadata(&target) {
                ensure!(!m.file_type().is_symlink(), "refusing to overwrite symlink {}", target.display());
                ensure!(force, "{} already exists (use --force to overwrite)", target.display());
            }
            Ok((parent, target))
        })();
        match prep {
            Ok((parent, target)) => {
                by_frame.insert(e.seq_frame.unwrap(), (slot, parent, target));
            }
            Err(err) => results[slot].2 = Some(Err(err)),
        }
    }

    let write_frame = |e: &FileEntry, parent: &Path, target: &Path, parts: &[&[u8]]| -> Result<()> {
        let mut tmp = tempfile::Builder::new().prefix(".filmpack-").tempfile_in(parent)?;
        let mut h = blake3::Hasher::new();
        let mut n = 0u64;
        {
            let mut out = BufWriter::with_capacity(IO_BUF, tmp.as_file_mut());
            for part in parts {
                h.update(part);
                n += part.len() as u64;
                out.write_all(part)?;
            }
            out.flush()?;
        }
        ensure!(
            n == e.original_size && h.finalize().to_hex().as_str() == e.original_blake3,
            "original BLAKE3 mismatch after extraction"
        );
        set_normal_permissions(tmp.as_file())?;
        tmp.as_file().sync_all()?;
        tmp.persist(target).map_err(|e| e.error)?;
        Ok(())
    };

    let decoded = SliceReader::open(&reader.path, first.payload_offset, first.stored_size).and_then(|slice| {
        sequence::decode(&ffmpeg, slice, first.stored_size, |i, parts| {
            if let Some((slot, parent, target)) = by_frame.get(&(i as u32)) {
                let e = group[*slot].1;
                results[*slot].2 = Some(write_frame(e, parent, target, parts));
            }
            Ok(())
        })
    });
    let decode_err = decoded.err().map(|e| format!("{e:#}"));
    results
        .into_iter()
        .map(|(k, rel, r)| {
            let r = r.unwrap_or_else(|| {
                Err(anyhow::anyhow!(
                    "frame was not restored: {}",
                    decode_err.as_deref().unwrap_or("its frame is missing from the stream")
                ))
            });
            (k, rel, r)
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Verify masters
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MasterStatus {
    Ok,
    Mismatch,
    Missing,
}

#[derive(Debug, Default, Clone)]
pub struct VerifyReport {
    pub results: Vec<(String, MasterStatus)>,
}

impl VerifyReport {
    pub fn count(&self, s: MasterStatus) -> usize {
        self.results.iter().filter(|(_, r)| *r == s).count()
    }
    pub fn all_ok(&self) -> bool {
        self.results.iter().all(|(_, r)| *r == MasterStatus::Ok)
    }
}

/// Hash every original file the archive describes (masters for proxies,
/// originals for everything else) inside `vault_dir` and compare with the
/// manifest's `original_blake3`.
pub fn verify_masters(archive: &Path, vault_dir: &Path, quiet: bool) -> Result<VerifyReport> {
    let reader = ArchiveReader::open(archive)?;
    ensure!(vault_dir.is_dir(), "{} is not a directory", vault_dir.display());
    let mut report = VerifyReport::default();
    let total = reader.manifest.files.len();
    for (i, e) in reader.manifest.files.iter().enumerate() {
        let rel_s = e.proxy.as_ref().map(|p| p.master_path.as_str()).unwrap_or(&e.relative_path);
        let rel = sanitize_relative_path(rel_s)?;
        let path = vault_dir.join(rel);
        let status = if !path.is_file() {
            MasterStatus::Missing
        } else {
            let (h, n) = hash_file(&path)?;
            if n == e.original_size && h.to_hex().as_str() == e.original_blake3 {
                MasterStatus::Ok
            } else {
                MasterStatus::Mismatch
            }
        };
        if !quiet {
            let label = match status {
                MasterStatus::Ok => "ok      ",
                MasterStatus::Mismatch => "MISMATCH",
                MasterStatus::Missing => "MISSING ",
            };
            eprintln!("[{}/{total}] {label} {rel_s}", i + 1);
        }
        report.results.push((rel_s.to_owned(), status));
    }
    Ok(report)
}

// ---------------------------------------------------------------------------
// Inspect
// ---------------------------------------------------------------------------

pub fn inspect_text(r: &ArchiveReader) -> String {
    let m = &r.manifest;
    let mut s = String::new();
    let orig: u64 = m.files.iter().map(|f| f.original_size).sum();
    let unique: HashSet<u64> = m
        .files
        .iter()
        .filter(|f| f.codec != StoredCodec::ManifestOnly)
        .map(|f| f.payload_offset)
        .collect();
    s += &format!("archive   .film v{}  ({})\n", r.header.version, m.tool);
    s += &format!("mode      {:?}\n", m.mode);
    s += &format!("created   {}\n", m.created_utc);
    s += &format!(
        "files     {}  ({} unique payloads)\n",
        m.files.len(),
        unique.len()
    );
    s += &format!(
        "size      {} original -> {} archive\n",
        human(orig),
        human(r.file_len)
    );
    s += "manifest  BLAKE3 verified\n\n";
    s += &format!("{:<6} {:<9} {:>10} {:>10}  {:<16} {}\n", "CODEC", "KIND", "ORIGINAL", "STORED", "BLAKE3", "PATH");
    for f in &m.files {
        let mut line = format!(
            "{:<6} {:<9} {:>10} {:>10}  {:<16} {}",
            codec_label(f.codec),
            format!("{:?}", f.kind).to_lowercase(),
            human(f.original_size),
            match (f.dedup_of.is_some(), f.seq_frame) {
                (true, _) => "(dedup)".into(),
                (_, Some(0)) | (_, None) => human(f.stored_size),
                (_, Some(i)) => format!("(seq #{i})"),
            },
            &f.original_blake3[..16],
            f.relative_path
        );
        if let Some(p) = &f.proxy {
            line += &format!(
                "\n{:>40}-> {}  tc={} reel={} fps={} {}x{}{}",
                "",
                p.proxy_path,
                p.timecode.as_deref().unwrap_or("-"),
                p.reel_name.as_deref().unwrap_or("-"),
                p.fps.as_deref().unwrap_or("-"),
                p.width.unwrap_or(0),
                p.height.unwrap_or(0),
                p.lut.as_ref().map(|l| format!(" lut={l}")).unwrap_or_default()
            );
        }
        s += &line;
        s += "\n";
    }
    if !m.warnings.is_empty() {
        s += "\nwarnings:\n";
        for w in &m.warnings {
            s += &format!("  - {w}\n");
        }
    }
    s
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Temp files are created private (0600); give finished files ordinary
/// read permissions (0644) so other users/tools on a shared system can use them.
fn set_normal_permissions(_f: &File) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        _f.set_permissions(fs::Permissions::from_mode(0o644))?;
    }
    Ok(())
}

fn codec_label(c: StoredCodec) -> &'static str {
    match c {
        StoredCodec::Raw => "raw",
        StoredCodec::Zstd => "zstd",
        StoredCodec::Proxy => "proxy",
        StoredCodec::ManifestOnly => "hash",
        StoredCodec::WavPack => "wv",
        StoredCodec::Lepton => "lepton",
        StoredCodec::JpegXl => "jxl",
        StoredCodec::Sparse => "sparse",
        StoredCodec::Ffv1Seq => "ffv1",
    }
}

pub fn human(n: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 { format!("{n} B") } else { format!("{v:.1} {}", UNITS[u]) }
}

/// Current UTC time as RFC 3339, without pulling in a date crate.
pub fn utc_now_rfc3339() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    rfc3339_from_unix(secs)
}

pub fn rfc3339_from_unix(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3339() {
        assert_eq!(rfc3339_from_unix(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339_from_unix(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(rfc3339_from_unix(1_796_822_045), "2026-12-09T13:14:05Z");
    }

    #[test]
    fn selection() {
        let only = vec!["DAY01/".to_string(), "notes.txt".to_string()];
        assert!(selected("DAY01/a.mov", &only));
        assert!(selected("notes.txt", &only));
        assert!(!selected("DAY010/a.mov", &only));
        assert!(!selected("notes.txt.bak", &only));
        assert!(selected("anything", &[]));
    }

    #[test]
    fn human_sizes() {
        assert_eq!(human(512), "512 B");
        assert_eq!(human(1536), "1.5 KiB");
    }
}

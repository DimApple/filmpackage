//! Media classification, codec routing and ffprobe/ffmpeg proxy generation.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;

use crate::format::{ArchiveMode, MediaKind, ProxyMeta, StoredCodec};

/// Classify a file by extension (case-insensitive).
pub fn classify(path: &Path) -> MediaKind {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "pdf" | "fdx" | "ale" | "edl" | "xml" | "csv" | "cube" | "drp" | "prproj" | "mhl"
        | "txt" | "md" | "json" | "fcpxml" | "otio" | "srt" => MediaKind::Doc,
        "wav" | "bwf" | "aiff" | "aif" => MediaKind::Audio,
        "tif" | "tiff" | "dpx" | "png" | "bmp" | "jpg" | "jpeg" | "dng" | "ari" | "exr" => {
            MediaKind::Still
        }
        "mov" | "mp4" | "mxf" | "mts" | "m2ts" => MediaKind::Video,
        "braw" | "r3d" => MediaKind::CameraRaw,
        _ => MediaKind::Other,
    }
}

/// What the packer should try to do with a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// Store losslessly with this preferred codec (Zstd falls back to Raw
    /// automatically when it doesn't shrink the data).
    Lossless(StoredCodec),
    /// Transcode to an HEVC proxy via ffmpeg.
    Proxy,
    /// Record hash/size only (no usable decoder in this build).
    ManifestOnly,
}

pub fn route(kind: MediaKind, mode: ArchiveMode) -> Route {
    use MediaKind::*;
    match (kind, mode) {
        // Lossless(Zstd) means "best lossless codec"; codecs::preferred refines it.
        (Doc | Audio | Still | Other, _) => Route::Lossless(StoredCodec::Zstd),
        (Video | CameraRaw, ArchiveMode::Vault) => Route::Lossless(StoredCodec::Raw),
        (Video, ArchiveMode::Ship) => Route::Proxy,
        // Camera RAW gets a proxy only when a bridge can decode it; `pack`
        // downgrades this to ManifestOnly when none is available.
        (CameraRaw, ArchiveMode::Ship) => Route::Proxy,
    }
}

// ---------------------------------------------------------------------------
// Proxy encoding
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Encoder {
    /// libx265 software encode.
    Cpu,
    /// NVIDIA NVENC (hevc_nvenc).
    Nvenc,
}

impl Encoder {
    pub fn ffmpeg_name(self) -> &'static str {
        match self {
            Encoder::Cpu => "libx265",
            Encoder::Nvenc => "hevc_nvenc",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ProxySettings {
    pub encoder: Encoder,
    pub lut: Option<PathBuf>,
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
    /// braw-bridge, if it was found and runs. Without it .braw clips are
    /// recorded by hash only.
    pub braw_bridge: Option<PathBuf>,
}

/// Does this path name a Blackmagic RAW clip?
pub fn is_braw(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("braw"))
}

/// Locate braw-bridge: `FILMPACK_BRAW_BRIDGE`, then next to filmpack, then
/// `PATH`. It must answer `braw-bridge version` to count as found.
pub fn find_braw_bridge() -> Option<PathBuf> {
    let cand = std::env::var_os("FILMPACK_BRAW_BRIDGE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| find_tool("braw-bridge"))?;
    let ok = Command::new(&cand)
        .arg("version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .map(|o| o.status.success() && o.stdout.starts_with(b"braw-bridge"))
        .unwrap_or(false);
    ok.then_some(cand)
}

/// Find a tool next to our own executable first, then on `PATH`.
pub fn find_tool(name: &str) -> Option<PathBuf> {
    let exe_name = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    if let Ok(me) = std::env::current_exe()
        && let Some(dir) = me.parent() {
            let cand = dir.join(&exe_name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(&exe_name))
        .find(|p| p.is_file())
}

impl ProxySettings {
    /// Locate ffmpeg/ffprobe and check the requested encoder is compiled in.
    pub fn detect(encoder: Encoder, lut: Option<PathBuf>) -> Result<Self> {
        let ffmpeg = find_tool("ffmpeg").context(
            "ship mode needs ffmpeg: install it or put ffmpeg next to filmpack",
        )?;
        let ffprobe = find_tool("ffprobe").context(
            "ship mode needs ffprobe: install it or put ffprobe next to filmpack",
        )?;
        let out = Command::new(&ffmpeg)
            .args(["-hide_banner", "-encoders"])
            .stdin(Stdio::null())
            .output()
            .context("running ffmpeg -encoders")?;
        let list = String::from_utf8_lossy(&out.stdout);
        if !list.split_whitespace().any(|w| w == encoder.ffmpeg_name()) {
            bail!("this ffmpeg build has no {} encoder", encoder.ffmpeg_name());
        }
        if let Some(l) = &lut
            && !l.is_file() {
                bail!("LUT file not found: {}", l.display());
            }
        Ok(ProxySettings { encoder, lut, ffmpeg, ffprobe, braw_bridge: find_braw_bridge() })
    }
}

/// Metadata read from a master clip with ffprobe.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProbeInfo {
    pub timecode: Option<String>,
    pub reel_name: Option<String>,
    pub fps: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub has_video: bool,
    pub has_audio: bool,
    /// Frame count of the first video stream, when the container records it.
    pub frames: Option<u64>,
}

pub fn probe(settings: &ProxySettings, path: &Path) -> Result<ProbeInfo> {
    let out = Command::new(&settings.ffprobe)
        .args(["-v", "error", "-print_format", "json", "-show_format", "-show_streams"])
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .context("running ffprobe")?;
    if !out.status.success() {
        bail!(
            "ffprobe failed on {}: {}",
            path.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let v: Value = serde_json::from_slice(&out.stdout).context("parsing ffprobe output")?;
    Ok(parse_probe(&v))
}

fn tag(v: &Value, key: &str) -> Option<String> {
    v.get("tags")?
        .as_object()?
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .and_then(|(_, v)| v.as_str())
        .map(str::to_owned)
        .filter(|s| !s.trim().is_empty())
}

pub fn parse_probe(v: &Value) -> ProbeInfo {
    let empty = Vec::new();
    let streams = v.get("streams").and_then(Value::as_array).unwrap_or(&empty);
    let format = v.get("format").cloned().unwrap_or(Value::Null);
    let video = streams
        .iter()
        .find(|s| s.get("codec_type").and_then(Value::as_str) == Some("video"));

    let from_any = |key: &str| {
        tag(&format, key).or_else(|| streams.iter().find_map(|s| tag(s, key)))
    };

    let fps = video.and_then(|s| {
        ["r_frame_rate", "avg_frame_rate"]
            .iter()
            .filter_map(|k| s.get(*k).and_then(Value::as_str))
            .find(|r| !r.starts_with('0'))
            .map(str::to_owned)
    });
    let dim = |k: &str| video.and_then(|s| s.get(k)).and_then(Value::as_u64).map(|n| n as u32);

    ProbeInfo {
        timecode: from_any("timecode"),
        reel_name: from_any("reel_name").or_else(|| from_any("reel")),
        fps,
        width: dim("width"),
        height: dim("height"),
        has_video: video.is_some(),
        has_audio: streams
            .iter()
            .any(|s| s.get("codec_type").and_then(Value::as_str) == Some("audio")),
        frames: video
            .and_then(|s| s.get("nb_frames"))
            .and_then(|n| n.as_str().and_then(|t| t.parse().ok()).or_else(|| n.as_u64())),
    }
}

/// Where the proxy's pictures come from.
#[derive(Debug, Clone)]
pub enum ProxyInput {
    /// A file ffmpeg can read itself.
    File(PathBuf),
    /// Raw rgb48le frames on ffmpeg's stdin (from a RAW bridge), with audio
    /// (and metadata) optionally taken from a file ffmpeg can demux.
    Rgb48Pipe { width: u32, height: u32, rate: String, audio: Option<ProxyAudio> },
}

/// Build the ffmpeg argument list for a proxy encode. `lut_name` is a file
/// name relative to ffmpeg's working directory (we copy the LUT there so no
/// filtergraph escaping of arbitrary paths is needed).
pub fn proxy_args(
    input: &ProxyInput,
    output: &Path,
    info: &ProbeInfo,
    encoder: Encoder,
    lut_name: Option<&str>,
) -> Vec<std::ffi::OsString> {
    let mut a: Vec<std::ffi::OsString> = Vec::new();
    let mut push = |s: &str| a.push(s.into());
    for s in ["-hide_banner", "-loglevel", "error", "-y"] {
        push(s);
    }
    let rgb_pipe = matches!(input, ProxyInput::Rgb48Pipe { .. });
    match input {
        ProxyInput::File(path) => {
            a.push("-nostdin".into());
            a.push("-i".into());
            a.push(path.as_os_str().to_owned());
            for s in ["-map", "0:v:0", "-map", "0:a?", "-map_metadata", "0"] {
                a.push(s.into());
            }
        }
        ProxyInput::Rgb48Pipe { width, height, rate, audio } => {
            for s in ["-f", "rawvideo", "-pix_fmt", "rgb48le", "-video_size"] {
                a.push(s.into());
            }
            a.push(format!("{width}x{height}").into());
            a.push("-framerate".into());
            a.push(rate.into());
            a.push("-i".into());
            a.push("pipe:0".into());
            // All inputs first; -map options must come after every -i.
            let mut maps: Vec<&str> = vec!["-map", "0:v:0"];
            match audio {
                Some(ProxyAudio::Demux(src)) => {
                    a.push("-i".into());
                    a.push(src.as_os_str().to_owned());
                    maps.extend(["-map", "1:a?", "-map_metadata", "1"]);
                }
                Some(ProxyAudio::RawPcm { path, sample_fmt, rate, channels }) => {
                    a.push("-f".into());
                    a.push(sample_fmt.into());
                    a.push("-ar".into());
                    a.push(rate.to_string().into());
                    a.push("-ac".into());
                    a.push(channels.to_string().into());
                    a.push("-i".into());
                    a.push(path.as_os_str().to_owned());
                    maps.extend(["-map", "1:a"]);
                }
                None => {}
            }
            a.extend(maps.into_iter().map(Into::into));
        }
    }
    let mut push = |s: &str| a.push(s.into());

    // Cap at 1920 wide, keep even dimensions (4:2:0 needs them).
    let mut vf = String::from("scale=w=trunc(min(1920\\,iw)/2)*2:h=-2");
    if rgb_pipe {
        // RGB from a RAW decoder: convert to video-range Rec.709 YUV explicitly.
        vf.push_str(":out_color_matrix=bt709:out_range=tv");
    }
    if let Some(l) = lut_name {
        vf.push_str(&format!(",lut3d=file={l}"));
    }
    push("-vf");
    push(&vf);

    match encoder {
        Encoder::Cpu => {
            for s in [
                "-c:v", "libx265", "-preset", "medium", "-crf", "24",
                "-pix_fmt", "yuv420p10le", "-x265-params", "log-level=error",
            ] {
                push(s);
            }
        }
        Encoder::Nvenc => {
            for s in [
                "-c:v", "hevc_nvenc", "-preset", "p5", "-rc", "vbr", "-cq", "24",
                "-profile:v", "main10", "-pix_fmt", "p010le",
            ] {
                push(s);
            }
        }
    }
    for s in ["-tag:v", "hvc1", "-c:a", "aac", "-b:a", "256k"] {
        push(s);
    }
    if rgb_pipe {
        // Keep the camera's own metadata (camera, lens, scene/take...) from
        // the RAW file; MOV drops non-standard keys without this flag.
        for s in ["-colorspace", "bt709", "-movflags", "+use_metadata_tags"] {
            push(s);
        }
    }
    if let Some(tc) = &info.timecode {
        push("-timecode");
        push(tc);
    }
    if let Some(reel) = &info.reel_name {
        push("-metadata");
        push(&format!("reel_name={reel}"));
        push("-metadata:s:v:0");
        push(&format!("reel_name={reel}"));
    }
    push("-f");
    push("mov");
    a.push(output.as_os_str().to_owned());
    a
}

/// Transcode `master` into a proxy file inside `work_dir`. Returns the proxy
/// path and the metadata to record in the manifest.
pub fn make_proxy(
    settings: &ProxySettings,
    master: &Path,
    master_rel: &str,
    proxy_rel: &str,
    work_dir: &Path,
) -> Result<(PathBuf, ProxyMeta)> {
    if is_braw(master) {
        let bridge = settings
            .braw_bridge
            .as_deref()
            .context("braw-bridge not found")?;
        return make_braw_proxy(settings, bridge, master, master_rel, proxy_rel, work_dir);
    }
    let info = probe(settings, master)?;
    if !info.has_video {
        bail!("no video stream found");
    }
    let lut_name = stage_lut(settings, work_dir)?;
    let master_abs = plain_absolute(master);
    let args = proxy_args(
        &ProxyInput::File(master_abs),
        Path::new("proxy.mov"),
        &info,
        settings.encoder,
        lut_name,
    );
    let out = Command::new(&settings.ffmpeg)
        .args(&args)
        .current_dir(work_dir)
        .stdin(Stdio::null())
        .output()
        .context("running ffmpeg")?;
    if !out.status.success() {
        bail!("ffmpeg failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    finish_proxy(settings, work_dir, master_rel, proxy_rel, &info, None)
}

/// A full path in its ordinary form. (`fs::canonicalize` on Windows returns
/// `\\?\C:\...` paths, which not every external tool or SDK accepts.)
fn plain_absolute(p: &Path) -> PathBuf {
    std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf())
}

fn stage_lut(settings: &ProxySettings, work_dir: &Path) -> Result<Option<&'static str>> {
    match &settings.lut {
        Some(l) => {
            std::fs::copy(l, work_dir.join("lut.cube")).context("staging LUT")?;
            Ok(Some("lut.cube"))
        }
        None => Ok(None),
    }
}

/// Read back what actually landed in the proxy, rather than trusting that
/// ffmpeg honoured every flag, and refuse a proxy that would not relink.
fn finish_proxy(
    settings: &ProxySettings,
    work_dir: &Path,
    master_rel: &str,
    proxy_rel: &str,
    info: &ProbeInfo,
    decoder: Option<String>,
) -> Result<(PathBuf, ProxyMeta)> {
    let out_path = work_dir.join("proxy.mov");
    let got = probe(settings, &out_path)?;
    if info.timecode.is_some() && got.timecode != info.timecode {
        bail!(
            "proxy timecode {:?} does not match master {:?}",
            got.timecode,
            info.timecode
        );
    }
    if let (Some(want), Some(have)) = (info.frames, got.frames)
        && want != have
    {
        bail!("proxy has {have} frames but the master has {want}");
    }
    if info.reel_name.is_some() && got.reel_name != info.reel_name {
        bail!(
            "proxy reel name {:?} does not match master {:?}",
            got.reel_name,
            info.reel_name
        );
    }
    let meta = ProxyMeta {
        master_path: master_rel.to_owned(),
        proxy_path: proxy_rel.to_owned(),
        timecode: info.timecode.clone(),
        reel_name: info.reel_name.clone(),
        fps: info.fps.clone(),
        width: got.width,
        height: got.height,
        video_codec: "hevc".into(),
        encoder: settings.encoder.ffmpeg_name().into(),
        lut: settings
            .lut
            .as_ref()
            .and_then(|l| l.file_name())
            .map(|n| n.to_string_lossy().into_owned()),
        decoder,
        frames: info.frames,
    };
    Ok((out_path, meta))
}

// ---------------------------------------------------------------------------
// Blackmagic RAW via braw-bridge
// ---------------------------------------------------------------------------

/// What `braw-bridge probe` reports about a clip.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct BrawProbe {
    #[serde(default)]
    pub bridge_version: Option<String>,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub frame_count: u64,
    pub timecode: Option<String>,
    pub reel_name: Option<String>,
    #[serde(default)]
    pub camera_type: Option<String>,
    pub audio: Option<BrawAudio>,
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct BrawAudio {
    pub channels: u32,
    pub sample_rate: u32,
    pub bit_depth: u32,
    pub sample_count: u64,
}

/// The first line `braw-bridge frames` prints before the pixels.
#[derive(Debug, Clone, serde::Deserialize)]
struct BrawFramesHeader {
    width: u32,
    height: u32,
    pix_fmt: String,
    pipeline: String,
    frames: u64,
}

pub fn braw_probe(bridge: &Path, clip: &Path) -> Result<BrawProbe> {
    let out = Command::new(bridge)
        .arg("probe")
        .arg(clip)
        .stdin(Stdio::null())
        .output()
        .context("running braw-bridge probe")?;
    if !out.status.success() {
        bail!("braw-bridge probe failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    serde_json::from_slice(&out.stdout).context("parsing braw-bridge probe output")
}

/// Turn the SDK's float frame rate into the exact rational editors expect
/// (23.976 -> 24000/1001), so proxy and master timecode count the same way.
pub fn fps_rational(fps: f64) -> String {
    for base in [24u32, 30, 48, 60, 96, 120, 240] {
        let ntsc = f64::from(base) * 1000.0 / 1001.0;
        if (fps - ntsc).abs() < 0.002 {
            return format!("{}/1001", base * 1000);
        }
    }
    if (fps - fps.round()).abs() < 0.002 && fps >= 1.0 {
        return format!("{}/1", fps.round() as u64);
    }
    format!("{}/1000", (fps * 1000.0).round() as u64)
}

/// Read one `\n`-terminated line from a pipe without buffering past it, so the
/// rest of the stream can be handed to ffmpeg untouched.
fn read_header_line(r: &mut impl Read) -> Result<String> {
    let mut line = Vec::with_capacity(128);
    let mut byte = [0u8; 1];
    loop {
        let n = r.read(&mut byte)?;
        if n == 0 {
            bail!("braw-bridge ended before sending a header");
        }
        if byte[0] == b'\n' {
            break;
        }
        line.push(byte[0]);
        ensure!(line.len() <= 4096, "braw-bridge header is too long");
    }
    Ok(String::from_utf8(line)?)
}

fn make_braw_proxy(
    settings: &ProxySettings,
    bridge: &Path,
    master: &Path,
    master_rel: &str,
    proxy_rel: &str,
    work_dir: &Path,
) -> Result<(PathBuf, ProxyMeta)> {
    let master_abs = plain_absolute(master);
    let clip = braw_probe(bridge, &master_abs)?;
    ensure!(clip.frame_count > 0, "clip has no frames");
    let rate = fps_rational(clip.fps);
    let info = ProbeInfo {
        timecode: clip.timecode.clone().filter(|t| !t.is_empty()),
        reel_name: clip.reel_name.clone().filter(|r| !r.is_empty()),
        fps: Some(rate.clone()),
        width: Some(clip.width),
        height: Some(clip.height),
        has_video: true,
        has_audio: clip.audio.is_some(),
        frames: Some(clip.frame_count),
    };

    // Audio: let ffmpeg read it straight out of the .braw (it's a QuickTime
    // file) when it can; otherwise have the bridge extract it.
    let ffmpeg_sees_audio = probe(settings, &master_abs).map(|p| p.has_audio).unwrap_or(false);
    let audio = match (&clip.audio, ffmpeg_sees_audio) {
        (Some(_), true) | (None, _) => {
            if ffmpeg_sees_audio { Some(ProxyAudio::Demux(master_abs.clone())) } else { None }
        }
        (Some(a), false) => Some(extract_braw_audio(bridge, &master_abs, a, work_dir)?),
    };
    let lut_name = stage_lut(settings, work_dir)?;

    // GPU first; if the GPU decode fails for any reason, try once more on the CPU.
    let mut last_err = None;
    for pipeline in ["auto", "cpu"] {
        match run_braw_encode(settings, bridge, &master_abs, pipeline, &rate, &info, audio.as_ref(), lut_name, work_dir) {
            Ok(used) => {
                let decoder = format!(
                    "braw-bridge {}, SDK pipeline {used}",
                    clip.bridge_version.as_deref().unwrap_or("?")
                );
                return finish_proxy(settings, work_dir, master_rel, proxy_rel, &info, Some(decoder));
            }
            Err(e) => {
                let gpu_failed = pipeline == "auto";
                last_err = Some(e);
                if !gpu_failed {
                    break;
                }
            }
        }
    }
    Err(last_err.unwrap())
}

/// Audio for a proxy made from piped frames.
#[derive(Debug, Clone)]
pub enum ProxyAudio {
    /// ffmpeg can demux the master's own audio track.
    Demux(PathBuf),
    /// Raw little-endian PCM extracted by a bridge.
    RawPcm { path: PathBuf, sample_fmt: &'static str, rate: u32, channels: u32 },
}

fn extract_braw_audio(bridge: &Path, clip: &Path, a: &BrawAudio, work_dir: &Path) -> Result<ProxyAudio> {
    let sample_fmt = match a.bit_depth {
        16 => "s16le",
        24 => "s24le",
        32 => "s32le",
        other => bail!("unsupported audio bit depth {other}"),
    };
    let path = work_dir.join("audio.pcm");
    let out = File::create(&path)?;
    let status = Command::new(bridge)
        .arg("audio")
        .arg(clip)
        .stdin(Stdio::null())
        .stdout(out)
        .status()
        .context("running braw-bridge audio")?;
    ensure!(status.success(), "braw-bridge could not extract the audio");
    let expect = a.sample_count * u64::from(a.channels) * u64::from(a.bit_depth / 8);
    ensure!(std::fs::metadata(&path)?.len() == expect, "extracted audio has the wrong length");
    Ok(ProxyAudio::RawPcm { path, sample_fmt, rate: a.sample_rate, channels: a.channels })
}

#[allow(clippy::too_many_arguments)]
fn run_braw_encode(
    settings: &ProxySettings,
    bridge: &Path,
    clip: &Path,
    pipeline: &str,
    rate: &str,
    info: &ProbeInfo,
    audio: Option<&ProxyAudio>,
    lut_name: Option<&str>,
    work_dir: &Path,
) -> Result<String> {
    let mut dec = Command::new(bridge)
        .arg("frames")
        .arg(clip)
        .args(["--max-width", "1920", "--pipeline", pipeline])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting braw-bridge")?;
    let mut frames = dec.stdout.take().unwrap();
    let header = match read_header_line(&mut frames) {
        Ok(h) => h,
        Err(e) => {
            let out = dec.wait_with_output()?;
            bail!("{e}: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
    };
    let h: BrawFramesHeader = serde_json::from_str(&header).context("parsing braw-bridge header")?;
    ensure!(h.pix_fmt == "rgb48le", "braw-bridge sent unexpected pixel format {}", h.pix_fmt);
    ensure!(h.width > 0 && h.height > 0 && h.frames > 0, "braw-bridge decoded no frames");

    let input = ProxyInput::Rgb48Pipe {
        width: h.width,
        height: h.height,
        rate: rate.to_owned(),
        audio: audio.cloned(),
    };
    let args = proxy_args(&input, Path::new("proxy.mov"), info, settings.encoder, lut_name);
    let enc = Command::new(&settings.ffmpeg)
        .args(&args)
        .current_dir(work_dir)
        .stdin(Stdio::from(frames))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting ffmpeg")?;
    let enc_out = enc.wait_with_output().context("waiting for ffmpeg")?;
    let dec_out = dec.wait_with_output().context("waiting for braw-bridge")?;
    // ffmpeg's complaint is the useful one: if it stops early the bridge just
    // sees a closed pipe.
    if !enc_out.status.success() {
        bail!("ffmpeg failed: {}", String::from_utf8_lossy(&enc_out.stderr).trim());
    }
    if !dec_out.status.success() {
        bail!(
            "braw-bridge failed ({}): {}",
            dec_out.status,
            String::from_utf8_lossy(&dec_out.stderr).trim()
        );
    }
    Ok(h.pipeline)
}

/// Where a proxy for `master_rel` is written on unpack: same folder, same
/// stem, `.mov` extension.
pub fn proxy_rel_path(master_rel: &str) -> String {
    match master_rel.rfind('.') {
        Some(dot) if !master_rel[dot..].contains('/') => format!("{}.mov", &master_rel[..dot]),
        _ => format!("{master_rel}.mov"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classification() {
        assert_eq!(classify(Path::new("a/Script.FDX")), MediaKind::Doc);
        assert_eq!(classify(Path::new("show.cube")), MediaKind::Doc);
        assert_eq!(classify(Path::new("sound/101-1.WAV")), MediaKind::Audio);
        assert_eq!(classify(Path::new("plate.0001.dpx")), MediaKind::Still);
        assert_eq!(classify(Path::new("A001C002.MXF")), MediaKind::Video);
        assert_eq!(classify(Path::new("A001.braw")), MediaKind::CameraRaw);
        assert_eq!(classify(Path::new("README")), MediaKind::Other);
    }

    #[test]
    fn routing() {
        use ArchiveMode::*;
        assert_eq!(route(MediaKind::Video, Vault), Route::Lossless(StoredCodec::Raw));
        assert_eq!(route(MediaKind::Video, Ship), Route::Proxy);
        assert_eq!(route(MediaKind::Doc, Ship), Route::Lossless(StoredCodec::Zstd));
        assert_eq!(route(MediaKind::Audio, Ship), Route::Lossless(StoredCodec::Zstd));
        assert_eq!(route(MediaKind::CameraRaw, Vault), Route::Lossless(StoredCodec::Raw));
        assert_eq!(route(MediaKind::CameraRaw, Ship), Route::Proxy);
    }

    #[test]
    fn frame_rates_become_exact_rationals() {
        assert_eq!(fps_rational(23.976), "24000/1001");
        assert_eq!(fps_rational(23.976_025), "24000/1001");
        assert_eq!(fps_rational(24.0), "24/1");
        assert_eq!(fps_rational(25.0), "25/1");
        assert_eq!(fps_rational(29.97), "30000/1001");
        assert_eq!(fps_rational(59.94), "60000/1001");
        assert_eq!(fps_rational(60.0), "60/1");
        assert_eq!(fps_rational(119.88), "120000/1001");
        assert_eq!(fps_rational(12.5), "12500/1000");
    }

    #[test]
    fn raw_pipe_args() {
        let info = ProbeInfo { timecode: Some("01:00:00:00".into()), ..Default::default() };
        let input = ProxyInput::Rgb48Pipe {
            width: 2304,
            height: 1296,
            rate: "24000/1001".into(),
            audio: Some(ProxyAudio::Demux("clip.braw".into())),
        };
        let joined: String = proxy_args(&input, Path::new("p.mov"), &info, Encoder::Cpu, None)
            .into_iter()
            .map(|s| s.into_string().unwrap())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(joined.contains("-f rawvideo -pix_fmt rgb48le -video_size 2304x1296 -framerate 24000/1001 -i pipe:0"));
        assert!(joined.contains("-i pipe:0 -i clip.braw -map 0:v:0 -map 1:a? -map_metadata 1"));
        assert!(joined.contains("out_color_matrix=bt709"));
        assert!(!joined.contains("-nostdin"));
    }

    #[test]
    fn proxy_paths() {
        assert_eq!(proxy_rel_path("DAY1/A001C002.mxf"), "DAY1/A001C002.mov");
        assert_eq!(proxy_rel_path("DAY1/A001C002.mov"), "DAY1/A001C002.mov");
        assert_eq!(proxy_rel_path("v1.0/clip"), "v1.0/clip.mov");
    }

    #[test]
    fn probe_parsing_prefers_tmcd_tags() {
        let v: Value = serde_json::from_str(
            r#"{"streams":[
                {"codec_type":"video","width":3840,"height":2160,"r_frame_rate":"24000/1001","tags":{}},
                {"codec_type":"data","tags":{"reel_name":"A001","timecode":"01:00:00:00"}}],
              "format":{"tags":{}}}"#,
        )
        .unwrap();
        let p = parse_probe(&v);
        assert_eq!(p.timecode.as_deref(), Some("01:00:00:00"));
        assert_eq!(p.reel_name.as_deref(), Some("A001"));
        assert_eq!(p.fps.as_deref(), Some("24000/1001"));
        assert_eq!((p.width, p.height), (Some(3840), Some(2160)));
        assert!(p.has_video);
    }

    #[test]
    fn proxy_args_contain_required_flags() {
        let info = ProbeInfo {
            timecode: Some("10:00:00:00".into()),
            reel_name: Some("A001".into()),
            ..Default::default()
        };
        let args: Vec<String> = proxy_args(&ProxyInput::File("in.mov".into()), Path::new("out.mov"), &info, Encoder::Cpu, Some("lut.cube"))
            .into_iter()
            .map(|s| s.into_string().unwrap())
            .collect();
        let joined = args.join(" ");
        assert!(joined.contains("-pix_fmt yuv420p10le"));
        assert!(joined.contains("-tag:v hvc1"));
        assert!(joined.contains("-timecode 10:00:00:00"));
        assert!(joined.contains("reel_name=A001"));
        assert!(joined.contains("scale=w=trunc(min(1920\\,iw)/2)*2:h=-2,lut3d=file=lut.cube"));
    }
}

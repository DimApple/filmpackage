//! Media classification, codec routing and ffprobe/ffmpeg proxy generation.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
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
        // Milestone 1: audio and stills use Zstd; WavPack / JPEG-XL arrive in M2.
        (Doc | Audio | Still | Other, _) => Route::Lossless(StoredCodec::Zstd),
        (Video | CameraRaw, ArchiveMode::Vault) => Route::Lossless(StoredCodec::Raw),
        (Video, ArchiveMode::Ship) => Route::Proxy,
        // braw-bridge arrives in Milestone 3.
        (CameraRaw, ArchiveMode::Ship) => Route::ManifestOnly,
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
        Ok(ProxySettings { encoder, lut, ffmpeg, ffprobe })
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
    }
}

/// Build the ffmpeg argument list for a proxy encode. `lut_name` is a file
/// name relative to ffmpeg's working directory (we copy the LUT there so no
/// filtergraph escaping of arbitrary paths is needed).
pub fn proxy_args(
    input: &Path,
    output: &Path,
    info: &ProbeInfo,
    encoder: Encoder,
    lut_name: Option<&str>,
) -> Vec<std::ffi::OsString> {
    let mut a: Vec<std::ffi::OsString> = Vec::new();
    let mut push = |s: &str| a.push(s.into());
    for s in ["-nostdin", "-hide_banner", "-loglevel", "error", "-y", "-i"] {
        push(s);
    }
    a.push(input.as_os_str().to_owned());
    let mut push = |s: &str| a.push(s.into());
    for s in ["-map", "0:v:0", "-map", "0:a?", "-map_metadata", "0"] {
        push(s);
    }

    // Cap at 1920 wide, keep even dimensions (4:2:0 needs them).
    let mut vf = String::from("scale=w=trunc(min(1920\\,iw)/2)*2:h=-2");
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
    let info = probe(settings, master)?;
    if !info.has_video {
        bail!("no video stream found");
    }
    let lut_name = match &settings.lut {
        Some(l) => {
            std::fs::copy(l, work_dir.join("lut.cube")).context("staging LUT")?;
            Some("lut.cube")
        }
        None => None,
    };
    let master_abs = std::fs::canonicalize(master).unwrap_or_else(|_| master.to_path_buf());
    let out_path = work_dir.join("proxy.mov");
    let args = proxy_args(&master_abs, Path::new("proxy.mov"), &info, settings.encoder, lut_name);
    let out = Command::new(&settings.ffmpeg)
        .args(&args)
        .current_dir(work_dir)
        .stdin(Stdio::null())
        .output()
        .context("running ffmpeg")?;
    if !out.status.success() {
        bail!("ffmpeg failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }

    // Read back what actually landed in the proxy, rather than trusting
    // that ffmpeg honoured every flag.
    let got = probe(settings, &out_path)?;
    let (w, h) = (got.width, got.height);
    let meta = ProxyMeta {
        master_path: master_rel.to_owned(),
        proxy_path: proxy_rel.to_owned(),
        timecode: info.timecode.clone(),
        reel_name: info.reel_name.clone(),
        fps: info.fps.clone(),
        width: w,
        height: h,
        video_codec: "hevc".into(),
        encoder: settings.encoder.ffmpeg_name().into(),
        lut: settings
            .lut
            .as_ref()
            .and_then(|l| l.file_name())
            .map(|n| n.to_string_lossy().into_owned()),
    };
    if info.timecode.is_some() && got.timecode != info.timecode {
        bail!(
            "proxy timecode {:?} does not match master {:?}",
            got.timecode,
            info.timecode
        );
    }
    Ok((out_path, meta))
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
        assert_eq!(route(MediaKind::CameraRaw, Ship), Route::ManifestOnly);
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
        let args: Vec<String> = proxy_args(Path::new("in.mov"), Path::new("out.mov"), &info, Encoder::Cpu, Some("lut.cube"))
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

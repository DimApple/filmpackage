//! Milestone 1 acceptance tests: drive the real `filmpack` binary through
//! pack -> inspect -> unpack -> verify-masters in both modes.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use filmpack::format::*;

const BIN: &str = env!("CARGO_BIN_EXE_filmpack");

fn run(args: &[&str]) -> Output {
    let out = Command::new(BIN).args(args).output().expect("run filmpack");
    eprintln!(
        "$ filmpack {}\n{}{}",
        args.join(" "),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn run_ok(args: &[&str]) -> String {
    let out = run(args);
    assert!(out.status.success(), "filmpack {args:?} failed");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

fn have_ffmpeg() -> bool {
    let ok = |t: &str| Command::new(t).arg("-version").output().map(|o| o.status.success()).unwrap_or(false);
    let found = ok("ffmpeg") && ok("ffprobe");
    if !found {
        eprintln!("!!! ffmpeg/ffprobe not found: SKIPPING video parts of this test");
    }
    found
}

fn ffmpeg(args: &[&str]) {
    let st = Command::new("ffmpeg")
        .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-y"])
        .args(args)
        .status()
        .unwrap();
    assert!(st.success(), "ffmpeg {args:?}");
}

/// Deterministic incompressible bytes (xorshift), no rand dependency.
fn noise(len: usize, mut seed: u64) -> Vec<u8> {
    let mut v = Vec::with_capacity(len);
    while v.len() < len {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        v.extend_from_slice(&seed.to_le_bytes());
    }
    v.truncate(len);
    v
}

fn write(root: &Path, rel: &str, data: &[u8]) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, data).unwrap();
}

/// rel path -> BLAKE3 for every file under `root`.
fn tree_hashes(root: &Path) -> BTreeMap<String, String> {
    let mut m = BTreeMap::new();
    for e in walkdir::WalkDir::new(root) {
        let e = e.unwrap();
        if e.file_type().is_file() {
            let rel = e.path().strip_prefix(root).unwrap().to_str().unwrap().replace('\\', "/");
            m.insert(rel, blake3::hash(&fs::read(e.path()).unwrap()).to_hex().to_string());
        }
    }
    m
}

fn probe_json(path: &Path) -> serde_json::Value {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-print_format", "json", "-show_streams", "-show_format"])
        .arg(path)
        .output()
        .unwrap();
    serde_json::from_slice(&out.stdout).unwrap()
}

/// A small DIT card: docs, duplicates, audio, stills, junk, camera files.
fn build_sample_set(root: &Path, with_video: bool) {
    let csv: String = (0..2000).map(|i| format!("{i},A001C{i:03},01:00:{:02}:00,good take\n", i % 60)).collect();
    write(root, "DOCS/camera_report.csv", csv.as_bytes());
    write(root, "DOCS/script.fdx", "<FinalDraft><Content>INT. HOUSE - DAY</Content></FinalDraft>\n".repeat(300).as_bytes());
    write(root, "DOCS/show.cube", b"LUT_3D_SIZE 2\n0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n");
    write(root, "DOCS/empty.edl", b"");
    // Exact duplicates in different folders (e.g. a report copied to two cards).
    write(root, "DAY01/A_CAM/camera_report_copy.csv", csv.as_bytes());
    write(root, "DAY01/B_CAM/camera_report_copy.csv", csv.as_bytes());
    // Incompressible data must fall back to raw, never grow.
    write(root, "MISC/random.bin", &noise(300_000, 42));
    write(root, "MISC/name with spaces & ünïcödé.txt", b"hello film set\n");
    // Proprietary camera raw (fake bytes; no bridge in M1).
    write(root, "DAY01/A_CAM/A001_C001.braw", &noise(200_000, 7));

    if with_video {
        let a = root.join("DAY01/A_CAM");
        let snd = root.join("SOUND");
        fs::create_dir_all(&snd).unwrap();
        // ProRes master with timecode + reel name, 23.976, 24-bit PCM audio.
        ffmpeg(&[
            "-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=24000/1001",
            "-f", "lavfi", "-i", "sine=frequency=1000:sample_rate=48000",
            "-t", "1", "-c:v", "prores_ks", "-profile:v", "0", "-c:a", "pcm_s24le",
            "-timecode", "01:02:03:04", "-metadata:s:v:0", "reel_name=A001",
            s(&a.join("A001_C002.mov")),
        ]);
        // Odd-height MP4 without audio, wider than 1920: must scale to even 1920xN.
        ffmpeg(&[
            "-f", "lavfi", "-i", "testsrc=size=2560x1081:rate=25",
            "-t", "0.5", "-c:v", "mpeg4", "-q:v", "5",
            s(&root.join("DAY01/B_CAM/B001_C001.mp4")),
        ]);
        // Identical clip copied to a second folder: proxy must be reused.
        fs::copy(a.join("A001_C002.mov"), root.join("DAY01/B_CAM/A001_C002_backup.mov")).unwrap();
        // 24-bit polyphonic production audio.
        ffmpeg(&[
            "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000",
            "-t", "1", "-ac", "2", "-c:a", "pcm_s24le", s(&snd.join("101-1.wav")),
        ]);
    }
}

#[test]
fn vault_roundtrip_is_bit_exact() {
    let video = have_ffmpeg();
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("card");
    let out = tmp.path().join("restore");
    let arc = tmp.path().join("day01.film");
    build_sample_set(&src, video);

    let summary = run_ok(&["pack", s(&src), "-o", s(&arc), "--mode", "vault"]);
    // camera_report.csv exists 3x (2 dedups), plus the backup copy of the clip.
    let expected = if video { "3 deduplicated" } else { "2 deduplicated" };
    assert!(summary.contains(expected), "{summary}");

    // Header sanity straight off disk.
    let bytes = fs::read(&arc).unwrap();
    assert_eq!(&bytes[..8], b"FLMARC01");
    assert_eq!(&bytes[bytes.len() - 8..], b"ENDFLM01");
    let flags = u16::from_le_bytes([bytes[10], bytes[11]]);
    assert_eq!(flags & FLAG_SHIP_MODE, 0);

    let inspect = run_ok(&["inspect", s(&arc)]);
    assert!(inspect.contains("mode      Vault"));
    assert!(inspect.contains("manifest  BLAKE3 verified"));

    // Manifest-level checks.
    let r = ArchiveReader::open(&arc).unwrap();
    let get = |p: &str| r.manifest.files.iter().find(|f| f.relative_path == p).unwrap().clone();
    assert_eq!(get("DOCS/camera_report.csv").codec, StoredCodec::Zstd);
    assert!(get("DOCS/camera_report.csv").stored_size < get("DOCS/camera_report.csv").original_size / 4);
    assert_eq!(get("MISC/random.bin").codec, StoredCodec::Raw, "incompressible data must be stored raw");
    assert_eq!(get("DAY01/A_CAM/A001_C001.braw").codec, StoredCodec::Raw);
    let dup = get("DAY01/B_CAM/camera_report_copy.csv");
    assert_eq!(dup.dedup_of.as_deref(), Some("DAY01/A_CAM/camera_report_copy.csv"));
    assert_eq!(dup.payload_offset, get("DAY01/A_CAM/camera_report_copy.csv").payload_offset);
    if video {
        assert_eq!(get("DAY01/A_CAM/A001_C002.mov").codec, StoredCodec::Raw, "vault never re-encodes video");
        assert!(get("DAY01/B_CAM/A001_C002_backup.mov").dedup_of.is_some());
    }

    run_ok(&["unpack", s(&arc), "-o", s(&out)]);
    let a = tree_hashes(&src);
    let b = tree_hashes(&out);
    assert_eq!(a, b, "every file must round-trip bit-exactly");
    assert!(a.len() >= 9);

    let v = run_ok(&["verify-masters", s(&arc), "--vault", s(&src)]);
    assert!(v.contains("0 mismatched, 0 missing"), "{v}");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for p in [arc.clone(), out.join("DOCS/script.fdx")] {
            let mode = fs::metadata(&p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o644, "{} should be world-readable", p.display());
        }
    }
}

#[test]
fn ship_roundtrip_makes_relinkable_proxies() {
    if !have_ffmpeg() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("card");
    let out = tmp.path().join("dailies");
    let arc = tmp.path().join("dailies.film");
    build_sample_set(&src, true);
    let lut = src.join("DOCS/show.cube");

    let summary = run_ok(&["pack", s(&src), "-o", s(&arc), "--mode", "ship", "--lut", s(&lut)]);
    assert!(summary.contains("A001_C001.braw"), "braw without bridge must warn: {summary}");

    let bytes = fs::read(&arc).unwrap();
    assert_eq!(u16::from_le_bytes([bytes[10], bytes[11]]) & FLAG_SHIP_MODE, FLAG_SHIP_MODE);

    let inspect = run_ok(&["inspect", s(&arc)]);
    assert!(inspect.contains("tc=01:02:03:04 reel=A001 fps=24000/1001"), "{inspect}");
    assert!(inspect.contains("lut=show.cube"));

    let r = ArchiveReader::open(&arc).unwrap();
    let get = |p: &str| r.manifest.files.iter().find(|f| f.relative_path == p).unwrap().clone();
    let clip = get("DAY01/A_CAM/A001_C002.mov");
    assert_eq!(clip.codec, StoredCodec::Proxy);
    assert_eq!(
        clip.original_blake3,
        blake3::hash(&fs::read(src.join("DAY01/A_CAM/A001_C002.mov")).unwrap()).to_hex().to_string(),
        "manifest must carry the master's hash"
    );
    let backup = get("DAY01/B_CAM/A001_C002_backup.mov");
    assert_eq!(backup.payload_offset, clip.payload_offset, "identical masters share one proxy");
    assert_eq!(backup.proxy.as_ref().unwrap().proxy_path, "DAY01/B_CAM/A001_C002_backup.mov");
    assert_eq!(get("DAY01/A_CAM/A001_C001.braw").codec, StoredCodec::ManifestOnly);
    assert_eq!(get("SOUND/101-1.wav").codec, StoredCodec::WavPack);

    run_ok(&["unpack", s(&arc), "-o", s(&out)]);

    // Lossless parts are bit-exact.
    for rel in ["DOCS/camera_report.csv", "DOCS/script.fdx", "SOUND/101-1.wav", "MISC/random.bin", "DOCS/empty.edl"] {
        assert_eq!(fs::read(src.join(rel)).unwrap(), fs::read(out.join(rel)).unwrap(), "{rel}");
    }
    // Manifest-only camera raw is not extracted.
    assert!(!out.join("DAY01/A_CAM/A001_C001.braw").exists());

    // The proxy: 10-bit HEVC, hvc1 tag, timecode + reel preserved, audio kept.
    let p = probe_json(&out.join("DAY01/A_CAM/A001_C002.mov"));
    let streams = p["streams"].as_array().unwrap();
    let v = streams.iter().find(|s| s["codec_type"] == "video").unwrap();
    assert_eq!(v["codec_name"], "hevc");
    assert_eq!(v["codec_tag_string"], "hvc1");
    assert_eq!(v["pix_fmt"], "yuv420p10le");
    assert_eq!(v["r_frame_rate"], "24000/1001");
    assert!(streams.iter().any(|s| s["codec_type"] == "audio"), "audio must be kept");
    let tmcd = streams.iter().find(|s| s["codec_tag_string"] == "tmcd").expect("timecode track");
    assert_eq!(tmcd["tags"]["timecode"], "01:02:03:04");
    assert_eq!(tmcd["tags"]["reel_name"], "A001");

    // Wide odd-height clip scaled to <=1920 with even dimensions.
    let p = probe_json(&out.join("DAY01/B_CAM/B001_C001.mov"));
    let v = p["streams"].as_array().unwrap().iter().find(|s| s["codec_type"] == "video").unwrap().clone();
    let (w, h) = (v["width"].as_u64().unwrap(), v["height"].as_u64().unwrap());
    assert_eq!(w, 1920);
    assert_eq!(h % 2, 0, "height {h} must be even");

    // Masters (including the braw we only hashed) verify against the source card.
    let out_v = run_ok(&["verify-masters", s(&arc), "--vault", s(&src)]);
    assert!(out_v.contains("0 mismatched, 0 missing"), "{out_v}");
}

#[test]
fn verify_masters_catches_changed_and_missing_files() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("card");
    let arc = tmp.path().join("a.film");
    build_sample_set(&src, false);
    run_ok(&["pack", s(&src), "-o", s(&arc), "--mode", "vault", "-q"]);

    let mut b = fs::read(src.join("DAY01/A_CAM/A001_C001.braw")).unwrap();
    b[1000] ^= 1; // one flipped bit in a "camera" file
    fs::write(src.join("DAY01/A_CAM/A001_C001.braw"), b).unwrap();
    fs::remove_file(src.join("DOCS/script.fdx")).unwrap();

    let out = run(&["verify-masters", s(&arc), "--vault", s(&src)]);
    assert_eq!(out.status.code(), Some(1));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("1 mismatched, 1 missing"), "{text}");
}

#[test]
fn corruption_is_detected() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("card");
    let arc = tmp.path().join("a.film");
    build_sample_set(&src, false);
    run_ok(&["pack", s(&src), "-o", s(&arc), "--mode", "vault", "-q"]);
    let good = fs::read(&arc).unwrap();
    let r = ArchiveReader::open(&arc).unwrap();
    let raw = r.manifest.files.iter().find(|f| f.relative_path == "MISC/random.bin").unwrap().clone();
    let zst = r.manifest.files.iter().find(|f| f.relative_path == "DOCS/script.fdx").unwrap().clone();
    drop(r);

    // 1. Flip a byte inside a raw payload: that file must fail, nothing half-written.
    let mut bad = good.clone();
    bad[(raw.payload_offset + 10) as usize] ^= 0xFF;
    fs::write(&arc, &bad).unwrap();
    let out_dir = tmp.path().join("o1");
    let o = run(&["unpack", s(&arc), "-o", s(&out_dir), "-q"]);
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("MISC/random.bin"));
    assert!(!out_dir.join("MISC/random.bin").exists(), "corrupt file must not be left behind");
    assert!(out_dir.join("DOCS/camera_report.csv").exists(), "healthy files still extract");

    // 2. Flip a byte inside a zstd payload.
    let mut bad = good.clone();
    bad[(zst.payload_offset + zst.stored_size / 2) as usize] ^= 0x55;
    fs::write(&arc, &bad).unwrap();
    let o = run(&["unpack", s(&arc), "-o", s(&tmp.path().join("o2")), "-q", "--only", "DOCS/script.fdx"]);
    assert!(!o.status.success());

    // 3. Flip a byte in the manifest: refuse to open at all.
    let mut bad = good.clone();
    let n = bad.len();
    bad[n - 45] ^= 1;
    fs::write(&arc, &bad).unwrap();
    let o = run(&["inspect", s(&arc)]);
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("manifest BLAKE3 mismatch"));

    // 4. Truncation.
    fs::write(&arc, &good[..good.len() - 3]).unwrap();
    assert!(!run(&["inspect", s(&arc)]).status.success());
}

#[test]
fn single_file_random_access() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("card");
    let arc = tmp.path().join("a.film");
    build_sample_set(&src, false);
    run_ok(&["pack", s(&src), "-o", s(&arc), "--mode", "vault", "-q"]);
    let out = tmp.path().join("one");
    run_ok(&["unpack", s(&arc), "-o", s(&out), "--only", "DOCS/script.fdx"]);
    let got = tree_hashes(&out);
    assert_eq!(got.keys().collect::<Vec<_>>(), vec!["DOCS/script.fdx"]);
}

#[test]
fn malicious_paths_are_rejected_on_unpack() {
    let tmp = tempfile::tempdir().unwrap();
    for evil in ["../escape.txt", "/abs.txt", "C:/win.txt", "a\\..\\..\\b.txt", "ok/../../x"] {
        // Hand-craft an archive the packer would never produce.
        let arc = tmp.path().join("evil.film");
        let file = fs::File::create(&arc).unwrap();
        let mut w = ArchiveWriter::new(file, 0).unwrap();
        let data = b"pwned";
        use std::io::Write;
        w.out().write_all(data).unwrap();
        w.advance(data.len() as u64);
        let h = blake3::hash(data).to_hex().to_string();
        let m = Manifest {
            format_version: FORMAT_VERSION,
            created_utc: "2026-01-01T00:00:00Z".into(),
            mode: ArchiveMode::Vault,
            tool: "test".into(),
            files: vec![FileEntry {
                relative_path: evil.into(),
                kind: MediaKind::Other,
                codec: StoredCodec::Raw,
                original_size: 5,
                original_blake3: h.clone(),
                stored_size: 5,
                stored_blake3: h,
                payload_offset: HEADER_LEN,
                dedup_of: None,
                proxy: None,
                seq_frame: None,
            }],
            warnings: vec![],
        };
        w.finish(&m).unwrap();
        let out = tmp.path().join("inner").join("out");
        let o = run(&["unpack", s(&arc), "-o", s(&out), "-q"]);
        assert!(!o.status.success(), "{evil} must be rejected");
        let leaked: Vec<PathBuf> = walkdir::WalkDir::new(tmp.path())
            .into_iter()
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_file() && fs::read(e.path()).map(|d| d == b"pwned").unwrap_or(false))
            .map(|e| e.path().to_path_buf())
            .collect();
        assert!(leaked.is_empty(), "{evil} leaked to {leaked:?}");
    }
}

#[test]
fn refuses_to_overwrite_without_force() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("card");
    let arc = tmp.path().join("a.film");
    write(&src, "a.txt", b"one");
    run_ok(&["pack", s(&src), "-o", s(&arc), "--mode", "vault", "-q"]);
    assert!(!run(&["pack", s(&src), "-o", s(&arc), "--mode", "vault", "-q"]).status.success());
    run_ok(&["pack", s(&src), "-o", s(&arc), "--mode", "vault", "-q", "--force"]);
    let out = tmp.path().join("o");
    run_ok(&["unpack", s(&arc), "-o", s(&out), "-q"]);
    assert!(!run(&["unpack", s(&arc), "-o", s(&out), "-q"]).status.success());
    run_ok(&["unpack", s(&arc), "-o", s(&out), "-q", "--force"]);
}

#[test]
fn archive_inside_source_dir_is_not_packed_into_itself() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("card");
    write(&src, "a.txt", b"one");
    let arc = src.join("self.film");
    run_ok(&["pack", s(&src), "-o", s(&arc), "--mode", "vault", "-q"]);
    let r = ArchiveReader::open(&arc).unwrap();
    assert_eq!(r.manifest.files.len(), 1);
}

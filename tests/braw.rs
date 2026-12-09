//! Milestone 3: Blackmagic RAW proxies through braw-bridge.
//!
//! The SDK and real clips can't live in this repository (Blackmagic's licence
//! forbids redistributing the SDK), so the full test runs only when both are
//! pointed at from the environment:
//!
//!   FILMPACK_BRAW_BRIDGE=/path/to/braw-bridge   (built from bridges/braw-bridge)
//!   FILMPACK_TEST_BRAW=/path/to/clip.braw
//!
//! Without them it says so loudly and checks only the no-bridge behaviour.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use filmpack::format::*;

const BIN: &str = env!("CARGO_BIN_EXE_filmpack");

fn run_env(args: &[&str], bridge: Option<&str>) -> Output {
    let mut cmd = Command::new(BIN);
    cmd.args(args);
    match bridge {
        Some(b) => cmd.env("FILMPACK_BRAW_BRIDGE", b),
        None => cmd.env("FILMPACK_BRAW_BRIDGE", "/nonexistent/braw-bridge"),
    };
    let out = cmd.output().expect("run filmpack");
    eprintln!(
        "$ filmpack {}\n{}{}",
        args.join(" "),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn ok(args: &[&str], bridge: Option<&str>) -> String {
    let out = run_env(args, bridge);
    assert!(out.status.success(), "filmpack {args:?} failed");
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

fn have_ffmpeg() -> bool {
    let ok = |t: &str| Command::new(t).arg("-version").output().map(|o| o.status.success()).unwrap_or(false);
    ok("ffmpeg") && ok("ffprobe")
}

fn manifest(archive: &Path) -> Manifest {
    ArchiveReader::open(archive).unwrap().manifest
}

fn ffprobe(path: &Path) -> serde_json::Value {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-print_format", "json", "-show_format", "-show_streams", "-count_frames"])
        .arg(path)
        .output()
        .unwrap();
    assert!(out.status.success());
    serde_json::from_slice(&out.stdout).unwrap()
}

fn tag<'a>(v: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    v.get("tags")?.get(key)?.as_str()
}

#[test]
fn braw_without_bridge_is_recorded_by_hash_with_a_clear_warning() {
    if !have_ffmpeg() {
        eprintln!("!!! ffmpeg/ffprobe not found: SKIPPING");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let card = tmp.path().join("card");
    fs::create_dir_all(card.join("CLIPS")).unwrap();
    fs::write(card.join("CLIPS/A001_C001.braw"), b"not really a clip, but nobody can tell without the SDK").unwrap();
    let archive = tmp.path().join("ship.film");

    let log = ok(&["pack", s(&card), "-o", s(&archive), "--mode", "ship"], None);
    assert!(log.contains("braw-bridge not found"), "the warning must say what is missing");

    let m = manifest(&archive);
    let clip = m.files.iter().find(|f| f.relative_path == "CLIPS/A001_C001.braw").unwrap();
    assert_eq!(clip.codec, StoredCodec::ManifestOnly);
    assert!(m.warnings.iter().any(|w| w.contains("braw-bridge not found")));
    // The hash is still there, so the master can be verified later.
    ok(&["verify-masters", s(&archive), "--vault", s(&card)], None);
}

#[test]
fn real_braw_clip_becomes_a_relinkable_proxy() {
    let (Ok(bridge), Ok(clip)) = (std::env::var("FILMPACK_BRAW_BRIDGE"), std::env::var("FILMPACK_TEST_BRAW")) else {
        eprintln!(
            "!!! FILMPACK_BRAW_BRIDGE and FILMPACK_TEST_BRAW not set: SKIPPING the real-clip BRAW test \
             (see bridges/braw-bridge/README.md)"
        );
        return;
    };
    assert!(have_ffmpeg(), "ffmpeg/ffprobe are needed for this test");
    let bridge = bridge.as_str();

    // What the SDK says about the master.
    let probe = Command::new(bridge).arg("probe").arg(&clip).output().unwrap();
    assert!(probe.status.success(), "braw-bridge probe failed");
    let master: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
    let frames = master["frame_count"].as_u64().unwrap();
    let timecode = master["timecode"].as_str().map(str::to_owned);
    let reel = master["reel_name"].as_str().map(str::to_owned);
    let channels = master["audio"]["channels"].as_u64();

    let tmp = tempfile::tempdir().unwrap();
    let card = tmp.path().join("card");
    fs::create_dir_all(card.join("A001/CLIPS")).unwrap();
    fs::copy(&clip, card.join("A001/CLIPS/A001_C0001.braw")).unwrap();
    fs::write(card.join("A001/CLIPS/broken.braw"), b"a file that only looks like a clip").unwrap();
    fs::write(card.join("A001/report.csv"), b"clip,notes\nA001_C0001,good take\n").unwrap();
    let archive = tmp.path().join("ship.film");

    ok(&["pack", s(&card), "-o", s(&archive), "--mode", "ship"], Some(bridge));
    let m = manifest(&archive);

    // The real clip got a proxy; the fake one fell back to hash-only with a warning.
    let real = m.files.iter().find(|f| f.relative_path == "A001/CLIPS/A001_C0001.braw").unwrap();
    assert_eq!(real.codec, StoredCodec::Proxy);
    let meta = real.proxy.as_ref().unwrap();
    assert_eq!(meta.proxy_path, "A001/CLIPS/A001_C0001.mov", "same name as the master, so NLEs relink");
    assert_eq!(meta.frames, Some(frames));
    assert!(meta.decoder.as_deref().unwrap_or("").starts_with("braw-bridge"));
    let fake = m.files.iter().find(|f| f.relative_path == "A001/CLIPS/broken.braw").unwrap();
    assert_eq!(fake.codec, StoredCodec::ManifestOnly);
    assert!(m.warnings.iter().any(|w| w.contains("broken.braw")));

    // Unpack and check the proxy itself, not just what the manifest claims.
    let out = tmp.path().join("out");
    ok(&["unpack", s(&archive), "-o", s(&out)], Some(bridge));
    let proxy = out.join("A001/CLIPS/A001_C0001.mov");
    let p = ffprobe(&proxy);
    let streams = p["streams"].as_array().unwrap();
    let v = streams.iter().find(|s| s["codec_type"] == "video").unwrap();
    assert_eq!(v["codec_name"], "hevc");
    assert_eq!(v["codec_tag_string"], "hvc1");
    assert_eq!(v["pix_fmt"], "yuv420p10le");
    assert!(v["width"].as_u64().unwrap() <= 1920);
    assert_eq!(v["width"].as_u64().unwrap() % 2, 0);
    assert_eq!(v["nb_read_frames"].as_str().unwrap().parse::<u64>().unwrap(), frames, "every frame made it");
    let tmcd = streams.iter().find(|s| s["codec_tag_string"] == "tmcd").expect("a timecode track");
    assert_eq!(tag(tmcd, "timecode").map(str::to_owned), timecode, "timecode matches the master");
    assert_eq!(tag(tmcd, "reel_name").map(str::to_owned), reel, "reel name matches the master");
    if let Some(ch) = channels {
        let a = streams.iter().find(|s| s["codec_type"] == "audio").expect("audio kept");
        assert_eq!(a["channels"].as_u64(), Some(ch));
    }

    // And the original camera files still verify against the archive.
    ok(&["verify-masters", s(&archive), "--vault", s(&card)], Some(bridge));
}

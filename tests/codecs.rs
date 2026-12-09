//! Milestone 2 acceptance tests: specialised lossless codecs must restore
//! every file bit-for-bit (original_blake3 == unpacked_blake3).

use std::fs;
use std::path::Path;
use std::process::Command;

use filmpack::format::*;

const BIN: &str = env!("CARGO_BIN_EXE_filmpack");

fn run_ok(args: &[&str]) -> String {
    let out = Command::new(BIN).args(args).output().unwrap();
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    eprintln!("$ filmpack {}\n{text}", args.join(" "));
    assert!(out.status.success(), "filmpack {args:?} failed");
    text
}

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

fn have_ffmpeg() -> bool {
    let ok = Command::new("ffmpeg").arg("-version").output().map(|o| o.status.success()).unwrap_or(false);
    if !ok {
        eprintln!("!!! ffmpeg not found: SKIPPING image parts of this test");
    }
    ok
}

fn ffmpeg(args: &[&str]) {
    let st = Command::new("ffmpeg")
        .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-y"])
        .args(args)
        .status()
        .unwrap();
    assert!(st.success(), "ffmpeg {args:?}");
}

/// Small deterministic PRNG.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn noise(&mut self, amp: i32) -> i32 {
        (self.next() % (2 * amp as u64 + 1)) as i32 - amp
    }
}

fn chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut v = id.to_vec();
    v.extend_from_slice(&(body.len() as u32).to_le_bytes());
    v.extend_from_slice(body);
    if body.len() % 2 == 1 {
        v.push(0);
    }
    v
}

/// Production-style BWF: bext + iXML before the audio, a custom chunk after it.
fn bwf(channels: u16, bits: u16, float: bool, frames: usize, silent_from: u16, extra_tail: &[u8]) -> Vec<u8> {
    let bps = (bits / 8) as usize;
    let mut fmt = Vec::new();
    fmt.extend_from_slice(&(if float { 3u16 } else { 1u16 }).to_le_bytes());
    fmt.extend_from_slice(&channels.to_le_bytes());
    fmt.extend_from_slice(&48000u32.to_le_bytes());
    fmt.extend_from_slice(&(48000 * channels as u32 * bps as u32).to_le_bytes());
    fmt.extend_from_slice(&(channels * bps as u16).to_le_bytes());
    fmt.extend_from_slice(&bits.to_le_bytes());

    let mut bext = vec![0u8; 602];
    bext[..21].copy_from_slice(b"Scene 101 Take 1 Boom");
    bext[256..270].copy_from_slice(b"SoundDevices88");
    let ixml = b"<?xml version=\"1.0\"?><BWFXML><PROJECT>FILMPACK</PROJECT><SCENE>101</SCENE><TAKE>1</TAKE><TRACK_LIST><TRACK_COUNT>8</TRACK_COUNT></TRACK_LIST></BWFXML>";

    let mut rng = Rng(99);
    let mut data = Vec::with_capacity(frames * channels as usize * bps);
    for i in 0..frames {
        for c in 0..channels {
            if c >= silent_from {
                data.extend(std::iter::repeat_n(0u8, bps));
                continue;
            }
            let t = i as f64 / 48000.0;
            let sig = (t * 2.0 * std::f64::consts::PI * (220.0 + 110.0 * c as f64)).sin() * 0.3;
            if float {
                let v = sig as f32 + rng.noise(1000) as f32 * 1e-7;
                data.extend_from_slice(&v.to_le_bytes());
            } else {
                let full = (1i64 << (bits - 1)) as f64;
                let v = (sig * full) as i32 + rng.noise(48);
                data.extend_from_slice(&v.to_le_bytes()[..bps]);
            }
        }
    }

    let mut body = b"WAVE".to_vec();
    body.extend(chunk(b"bext", &bext));
    body.extend(chunk(b"fmt ", &fmt));
    body.extend(chunk(b"iXML", ixml));
    body.extend(chunk(b"data", &data));
    body.extend(chunk(b"fpTS", b"custom-chunk-after-audio: TC=01:00:00:00"));
    body.extend_from_slice(extra_tail);
    let mut f = b"RIFF".to_vec();
    f.extend_from_slice(&(body.len() as u32).to_le_bytes());
    f.extend(body);
    f
}

/// RF64 (>4 GB style header) with a ds64 chunk, 16-bit stereo.
fn rf64(frames: usize) -> Vec<u8> {
    let mut data = Vec::new();
    let mut rng = Rng(5);
    for _ in 0..frames * 2 {
        data.extend_from_slice(&(rng.noise(3000) as i16).to_le_bytes());
    }
    let mut ds64 = Vec::new();
    ds64.extend_from_slice(&0u64.to_le_bytes());
    ds64.extend_from_slice(&(data.len() as u64).to_le_bytes());
    ds64.extend_from_slice(&(frames as u64).to_le_bytes());
    ds64.extend_from_slice(&0u32.to_le_bytes());
    let mut fmt = Vec::new();
    for v in [1u16, 2] { fmt.extend_from_slice(&v.to_le_bytes()); }
    fmt.extend_from_slice(&48000u32.to_le_bytes());
    fmt.extend_from_slice(&(48000u32 * 4).to_le_bytes());
    for v in [4u16, 16] { fmt.extend_from_slice(&v.to_le_bytes()); }
    let mut f = b"RF64".to_vec();
    f.extend_from_slice(&u32::MAX.to_le_bytes());
    f.extend_from_slice(b"WAVE");
    f.extend(chunk(b"ds64", &ds64));
    f.extend(chunk(b"fmt ", &fmt));
    f.extend_from_slice(b"data");
    f.extend_from_slice(&u32::MAX.to_le_bytes());
    f.extend(data);
    f
}

/// 24-bit big-endian AIFF, mono.
fn aiff(frames: usize) -> Vec<u8> {
    let mut comm = Vec::new();
    comm.extend_from_slice(&1u16.to_be_bytes());
    comm.extend_from_slice(&(frames as u32).to_be_bytes());
    comm.extend_from_slice(&24u16.to_be_bytes());
    comm.extend_from_slice(&[0x40, 0x0E, 0xBB, 0x80, 0, 0, 0, 0, 0, 0]);
    let mut ssnd = vec![0u8; 8];
    let mut rng = Rng(11);
    for i in 0..frames {
        let v = ((i as f64 * 0.01).sin() * 4_000_000.0) as i32 + rng.noise(30);
        ssnd.extend_from_slice(&v.to_be_bytes()[1..]);
    }
    let be_chunk = |id: &[u8; 4], b: &[u8]| {
        let mut v = id.to_vec();
        v.extend_from_slice(&(b.len() as u32).to_be_bytes());
        v.extend_from_slice(b);
        if b.len() % 2 == 1 { v.push(0); }
        v
    };
    let mut body = b"AIFF".to_vec();
    body.extend(be_chunk(b"COMM", &comm));
    body.extend(be_chunk(b"SSND", &ssnd));
    let mut f = b"FORM".to_vec();
    f.extend_from_slice(&(body.len() as u32).to_be_bytes());
    f.extend(body);
    f
}

fn write(root: &Path, rel: &str, data: &[u8]) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, data).unwrap();
}

#[test]
fn m2_specialised_codecs_are_bit_exact() {
    let ff = have_ffmpeg();
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("card");
    let out = tmp.path().join("restore");
    let arc = tmp.path().join("m2.film");

    // --- audio ---------------------------------------------------------
    // The acceptance file: 8ch 24-bit BWF, tracks 3-8 silent, custom chunk.
    write(&src, "SOUND/101-1.wav", &bwf(8, 24, false, 48000, 2, b""));
    write(&src, "SOUND/float32.wav", &bwf(2, 32, true, 24000, 2, b""));
    write(&src, "SOUND/16bit.wav", &bwf(2, 16, false, 24000, 2, b""));
    write(&src, "SOUND/8bit.wav", &bwf(1, 8, false, 24000, 1, b"\x01"));
    write(&src, "SOUND/rf64.wav", &rf64(20000));
    write(&src, "SOUND/aiff24.aiff", &aiff(30000));
    // Recorder lost power: data chunk claims more than exists, odd tail.
    let mut crashed = bwf(2, 24, false, 20000, 2, b"");
    crashed.truncate(crashed.len() - 1003);
    write(&src, "SOUND/crashed.wav", &crashed);
    // Not really a WAV.
    write(&src, "SOUND/fake.wav", b"RIFF\x04\x00\x00\x00WAVEjunk-not-audio");

    // --- zero-padded camera file (pre-allocated clip) --------------------
    let mut clip = vec![0u8; 0];
    let mut rng = Rng(3);
    clip.extend((0..300_000).map(|_| rng.next() as u8));
    clip.extend(vec![0u8; 8 << 20]);
    clip.extend((0..1000).map(|_| rng.next() as u8));
    write(&src, "DAY01/A_CAM/A001_C009.mov", &clip);

    // --- stills --------------------------------------------------------
    if ff {
        let st = src.join("STILLS");
        fs::create_dir_all(&st).unwrap();
        let lavfi = "testsrc2=size=641x361:rate=1";
        let p = |n: &str| s(&st.join(n)).to_owned();
        ffmpeg(&["-f", "lavfi", "-i", lavfi, "-frames:v", "1", &p("ref.png")]);
        ffmpeg(&["-f", "lavfi", "-i", lavfi, "-frames:v", "1", "-q:v", "3", &p("ref.jpg")]);
        ffmpeg(&["-f", "lavfi", "-i", lavfi, "-frames:v", "1", "-pix_fmt", "rgb24", "-compression_algo", "raw", &p("plate8.tif")]);
        ffmpeg(&["-f", "lavfi", "-i", lavfi, "-frames:v", "1", "-pix_fmt", "rgb48le", "-compression_algo", "raw", &p("plate16.tiff")]);
        ffmpeg(&["-f", "lavfi", "-i", lavfi, "-frames:v", "1", "-pix_fmt", "rgb48be", "-compression_algo", "raw", &p("plate16be.tiff")]);
        ffmpeg(&["-f", "lavfi", "-i", lavfi, "-frames:v", "1", "-pix_fmt", "rgb24", "-compression_algo", "lzw", &p("lzw.tif")]);
        ffmpeg(&["-f", "lavfi", "-i", lavfi, "-frames:v", "1", "-pix_fmt", "bgr24", &p("odd_width.bmp")]);
        // A damaged JPEG must still round-trip (via fallback).
        let mut jpg = fs::read(st.join("ref.jpg")).unwrap();
        jpg.truncate(jpg.len() / 2);
        fs::write(st.join("broken.jpg"), jpg).unwrap();
    }

    run_ok(&["pack", s(&src), "-o", s(&arc), "--mode", "vault"]);
    let inspect = run_ok(&["inspect", s(&arc)]);
    assert!(inspect.contains("manifest  BLAKE3 verified"));

    let r = ArchiveReader::open(&arc).unwrap();
    let get = |p: &str| r.manifest.files.iter().find(|f| f.relative_path == p).unwrap_or_else(|| panic!("{p}")).clone();

    let bwf_e = get("SOUND/101-1.wav");
    assert_eq!(bwf_e.codec, StoredCodec::WavPack);
    let ratio = bwf_e.stored_size as f64 / bwf_e.original_size as f64;
    eprintln!("8ch BWF ratio: {ratio:.3}");
    assert!(ratio < 0.35, "8ch BWF with 6 silent tracks should shrink a lot: {ratio}");
    for p in ["SOUND/float32.wav", "SOUND/16bit.wav", "SOUND/rf64.wav", "SOUND/aiff24.aiff", "SOUND/crashed.wav"] {
        assert_eq!(get(p).codec, StoredCodec::WavPack, "{p}");
        assert!(get(p).stored_size < get(p).original_size, "{p}");
    }
    assert_ne!(get("SOUND/fake.wav").codec, StoredCodec::WavPack);
    assert!(get("SOUND/crashed.wav").stored_size < get("SOUND/crashed.wav").original_size * 9 / 10);
    // The stored payload is a standard WavPack stream.
    let bytes = fs::read(&arc).unwrap();
    assert_eq!(&bytes[bwf_e.payload_offset as usize..bwf_e.payload_offset as usize + 4], b"wvpk");

    let clip_e = get("DAY01/A_CAM/A001_C009.mov");
    assert_eq!(clip_e.codec, StoredCodec::Sparse);
    assert!(clip_e.stored_size < 400_000);

    if ff {
        assert_eq!(get("STILLS/ref.jpg").codec, StoredCodec::Lepton);
        assert!(get("STILLS/ref.jpg").stored_size < get("STILLS/ref.jpg").original_size);
        for p in ["STILLS/plate8.tif", "STILLS/plate16.tiff", "STILLS/odd_width.bmp"] {
            assert_eq!(get(p).codec, StoredCodec::JpegXl, "{p}");
        }
        // A truncated JPEG either survives Lepton bit-exactly or falls back.
        assert!(matches!(get("STILLS/broken.jpg").codec, StoredCodec::Lepton | StoredCodec::Zstd | StoredCodec::Raw));
        // Compressed TIFF / PNG take the general path.
        for p in ["STILLS/lzw.tif", "STILLS/ref.png"] {
            assert!(matches!(get(p).codec, StoredCodec::Zstd | StoredCodec::Raw), "{p}");
        }
    }

    run_ok(&["unpack", s(&arc), "-o", s(&out)]);
    // The acceptance criterion: original_blake3 == unpacked_blake3, every file.
    let mut checked = 0;
    for f in &r.manifest.files {
        let got = blake3::hash(&fs::read(out.join(&f.relative_path)).unwrap()).to_hex().to_string();
        assert_eq!(got, f.original_blake3, "{}", f.relative_path);
        assert_eq!(fs::read(out.join(&f.relative_path)).unwrap(), fs::read(src.join(&f.relative_path)).unwrap());
        checked += 1;
    }
    assert!(checked >= if ff { 17 } else { 9 });
    let v = run_ok(&["verify-masters", s(&arc), "--vault", s(&src)]);
    assert!(v.contains("0 mismatched, 0 missing"));
}

#[test]
fn corrupt_wavpack_payload_is_rejected_before_decoding() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("card");
    let arc = tmp.path().join("a.film");
    write(&src, "a.wav", &bwf(2, 24, false, 20000, 2, b""));
    run_ok(&["pack", s(&src), "-o", s(&arc), "--mode", "vault", "-q"]);
    let r = ArchiveReader::open(&arc).unwrap();
    let e = r.manifest.files[0].clone();
    assert_eq!(e.codec, StoredCodec::WavPack);
    drop(r);
    let mut b = fs::read(&arc).unwrap();
    b[(e.payload_offset + e.stored_size / 2) as usize] ^= 0x10;
    fs::write(&arc, b).unwrap();
    let o = Command::new(BIN).args(["unpack", s(&arc), "-o", s(&tmp.path().join("o"))]).output().unwrap();
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("stored payload BLAKE3 mismatch"));
    assert!(!tmp.path().join("o/a.wav").exists());
}

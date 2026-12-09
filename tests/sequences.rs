//! Milestone 3: numbered DPX/TIFF sequences -> FFV1 + header sidecars.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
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

fn ok(args: &[&str]) -> String {
    let out = run(args);
    assert!(out.status.success(), "filmpack {args:?} failed");
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

fn have_ffmpeg() -> bool {
    let found = Command::new("ffmpeg").arg("-version").output().map(|o| o.status.success()).unwrap_or(false);
    if !found {
        eprintln!("!!! ffmpeg not found: SKIPPING sequence tests");
    }
    found
}

/// Grainy gradient frames with real high-bit-depth detail.
fn frames(dir: &Path, pattern: &str, count: u32, pix_fmt: &str, extra: &[&str]) {
    fs::create_dir_all(dir).unwrap();
    let src = "gradients=s=96x54:r=24:speed=0.05:c0=0x203040:c1=0xd0b090,format=gbrp16le,\
               geq=r='clip(r(X\\,Y)+(random(0)-0.5)*1800\\,0\\,65535)':\
               g='clip(g(X\\,Y)+(random(1)-0.5)*1800\\,0\\,65535)':\
               b='clip(b(X\\,Y)+(random(2)-0.5)*1800\\,0\\,65535)'";
    let st = Command::new("ffmpeg")
        .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", src])
        .args(["-frames:v", &count.to_string(), "-pix_fmt", pix_fmt])
        .args(extra)
        .arg(dir.join(pattern))
        .status()
        .unwrap();
    assert!(st.success());
}

fn tree(root: &Path) -> BTreeMap<String, String> {
    let mut m = BTreeMap::new();
    for e in walkdir::WalkDir::new(root).sort_by_file_name() {
        let e = e.unwrap();
        if e.file_type().is_file() {
            let rel = e.path().strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
            m.insert(rel, blake3::hash(&fs::read(e.path()).unwrap()).to_hex().to_string());
        }
    }
    m
}

fn manifest(archive: &Path) -> Manifest {
    ArchiveReader::open(archive).unwrap().manifest
}

fn codecs_under(m: &Manifest, dir: &str) -> Vec<StoredCodec> {
    let mut v: Vec<_> = m.files.iter().filter(|f| f.relative_path.starts_with(dir)).map(|f| f.codec).collect();
    v.dedup();
    v
}

#[test]
fn dpx_and_tiff_sequences_are_bit_exact_and_smaller() {
    if !have_ffmpeg() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("scans");
    frames(&src.join("dpx10"), "reel1_%07d.dpx", 6, "gbrp10le", &["-c:v", "dpx"]);
    frames(&src.join("dpx12"), "f.%04d.dpx", 4, "gbrp12le", &["-c:v", "dpx"]);
    frames(&src.join("dpx16"), "f.%04d.dpx", 4, "rgb48le", &["-c:v", "dpx"]);
    frames(&src.join("dpx8"), "f.%04d.dpx", 4, "rgb24", &["-c:v", "dpx"]);
    frames(&src.join("dpxa"), "f.%04d.dpx", 3, "rgba", &["-c:v", "dpx"]);
    frames(&src.join("tif16"), "plate_%03d.tif", 4, "rgb48le", &["-compression_algo", "raw"]);
    frames(&src.join("tif8"), "plate_%03d.tiff", 4, "rgb24", &["-compression_algo", "raw"]);
    fs::write(src.join("dpx10/notes.txt"), b"scanned at 4K, downsized for test").unwrap();

    let archive = tmp.path().join("scans.film");
    ok(&["pack", s(&src), "-o", s(&archive), "--mode", "vault"]);
    let m = manifest(&archive);
    for dir in ["dpx10/", "dpx12/", "dpx16/", "dpx8/", "dpxa/", "tif16/", "tif8/"] {
        assert_eq!(codecs_under(&m, &format!("{dir}f"))
            .into_iter()
            .chain(codecs_under(&m, &format!("{dir}reel")))
            .chain(codecs_under(&m, &format!("{dir}plate")))
            .collect::<Vec<_>>(), vec![StoredCodec::Ffv1Seq], "{dir} should be one FFV1 sequence");
    }
    // Every frame of a sequence points at the same payload, numbered in order.
    let dpx10: Vec<&FileEntry> = m.files.iter().filter(|f| f.relative_path.starts_with("dpx10/reel1")).collect();
    assert_eq!(dpx10.len(), 6);
    assert!(dpx10.iter().all(|f| f.payload_offset == dpx10[0].payload_offset));
    assert_eq!(dpx10.iter().map(|f| f.seq_frame.unwrap()).collect::<Vec<_>>(), vec![0, 1, 2, 3, 4, 5]);

    let original: u64 = m.files.iter().map(|f| f.original_size).sum();
    let archive_len = fs::metadata(&archive).unwrap().len();
    assert!(archive_len < original * 3 / 4, "FFV1 should beat the raw frames clearly ({archive_len} vs {original})");

    let out = tmp.path().join("out");
    ok(&["unpack", s(&archive), "-o", s(&out)]);
    assert_eq!(tree(&src), tree(&out), "every frame restored byte for byte");
    ok(&["verify-masters", s(&archive), "--vault", s(&src)]);

    // Pull one frame out of the middle of a sequence.
    let one = tmp.path().join("one");
    ok(&["unpack", s(&archive), "-o", s(&one), "--only", "dpx10/reel1_0000004.dpx"]);
    let got = tree(&one);
    assert_eq!(got.len(), 1);
    assert_eq!(got["dpx10/reel1_0000004.dpx"], tree(&src)["dpx10/reel1_0000004.dpx"]);

    // Ship mode stores sequences the same way (they are masters, not video).
    let ship = tmp.path().join("ship.film");
    ok(&["pack", s(&src), "-o", s(&ship), "--mode", "ship"]);
    assert!(manifest(&ship).files.iter().any(|f| f.codec == StoredCodec::Ffv1Seq));
}

#[test]
fn odd_frames_fall_back_to_per_file_storage_without_loss() {
    if !have_ffmpeg() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("scans");

    // A sequence whose last frame is a different size (a re-scan dropped in).
    frames(&src.join("mixed"), "f.%04d.dpx", 3, "gbrp10le", &["-c:v", "dpx"]);
    let tmp2 = tmp.path().join("big");
    let st = Command::new("ffmpeg")
        .args(["-nostdin", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "testsrc2=s=128x72", "-frames:v", "1", "-pix_fmt", "gbrp10le", "-c:v", "dpx"])
        .arg(tmp2.with_extension("dpx"))
        .status()
        .unwrap();
    assert!(st.success());
    fs::copy(tmp2.with_extension("dpx"), src.join("mixed/f.0004.dpx")).unwrap();

    // A sequence where one frame has a stray bit set in the 10-bit padding,
    // which FFV1 cannot carry: filmpack must notice and not lose it.
    frames(&src.join("dirty"), "f.%04d.dpx", 3, "gbrp10le", &["-c:v", "dpx"]);
    let dirty = src.join("dirty/f.0002.dpx");
    let mut d = fs::read(&dirty).unwrap();
    let field: [u8; 4] = d[4..8].try_into().unwrap();
    let little = d.starts_with(b"XPDS");
    let off = if little { u32::from_le_bytes(field) } else { u32::from_be_bytes(field) } as usize;
    // The two spare bits of a method-A word are its lowest bits.
    let lowest = if little { off } else { off + 3 };
    d[lowest] |= 0x01;
    fs::write(&dirty, &d).unwrap();

    // Compressed frames are not split either.
    frames(&src.join("lzw"), "p_%02d.tif", 3, "rgb24", &["-compression_algo", "lzw"]);

    let archive = tmp.path().join("a.film");
    let log = ok(&["pack", s(&src), "-o", s(&archive), "--mode", "vault"]);
    assert!(log.contains("storing these frames one by one"));
    let m = manifest(&archive);
    assert!(m.files.iter().all(|f| f.codec != StoredCodec::Ffv1Seq), "none of these may become FFV1");

    let out = tmp.path().join("out");
    ok(&["unpack", s(&archive), "-o", s(&out)]);
    assert_eq!(tree(&src), tree(&out));
}

#[test]
fn damaged_sequence_payload_is_refused() {
    if !have_ffmpeg() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("scans");
    frames(&src.join("dpx10"), "f.%04d.dpx", 4, "gbrp10le", &["-c:v", "dpx"]);
    let archive = tmp.path().join("a.film");
    ok(&["pack", s(&src), "-o", s(&archive), "--mode", "vault"]);
    let m = manifest(&archive);
    let e = &m.files[0];
    assert_eq!(e.codec, StoredCodec::Ffv1Seq);

    let mut bytes = fs::read(&archive).unwrap();
    bytes[(e.payload_offset + e.stored_size / 2) as usize] ^= 0x40;
    fs::write(&archive, &bytes).unwrap();

    let out = run(&["unpack", s(&archive), "-o", s(&tmp.path().join("out"))]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("stored payload BLAKE3 mismatch"));
    assert!(!tmp.path().join("out/dpx10/f.0001.dpx").exists(), "nothing half-restored is left behind");
}

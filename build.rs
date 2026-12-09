//! Compiles the vendored WavPack C library (BSD-3-Clause, see
//! vendor/wavpack/COPYING). Plain C with no generated bindings, so it builds
//! the same with gcc/clang on Linux/macOS and with MSVC / clang-cl
//! (cargo-xwin) for Windows.
fn main() {
    let files = [
        "common_utils", "decorr_utils", "entropy_utils", "extra1", "extra2", "open_utils",
        "open_raw", "pack", "pack_dns", "pack_floats", "pack_utils", "read_words", "tags",
        "tag_utils", "unpack", "unpack_floats", "unpack_seek", "unpack_utils", "write_words",
    ];
    let mut b = cc::Build::new();
    b.include("vendor/wavpack/include").include("vendor/wavpack/src").warnings(false);
    if b.get_compiler().is_like_msvc() {
        b.define("_CRT_SECURE_NO_WARNINGS", None);
    }
    for f in files {
        b.file(format!("vendor/wavpack/src/{f}.c"));
    }
    b.compile("wavpack");
    println!("cargo:rerun-if-changed=vendor/wavpack");
    println!("cargo:rerun-if-changed=build.rs");
}

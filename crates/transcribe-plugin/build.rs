//! Build script for `minutes-transcribe-plugin`.
//!
//! 1. Compiles `cpp/transcribe_debug_noop.cpp` into a static archive linked with
//!    `+whole-archive` BEFORE `libtranscribe.a` so upstream `transcribe-debug.cpp.o`
//!    (and its `TRANSCRIBE_DUMP_DIR` env hook + unsynchronized globals) is never
//!    linked into the production plugin (RFC 0010 Section 3.2).
//! 2. On Linux, passes `-Wl,--exclude-libs,ALL` to the `cdylib` link so static
//!    C/C++ archive symbols (`ggml_*`, `transcribe_*`) are never re-exported,
//!    avoiding any conflict with `rustc`'s own generated version script.

fn main() {
    println!("cargo:rerun-if-changed=cpp/transcribe_debug_noop.cpp");
    println!("cargo:rerun-if-changed=include/minutes_transcribe.h");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();

    let mut build = cc::Build::new();
    build
        .cpp(true)
        .file("cpp/transcribe_debug_noop.cpp")
        .pic(true);

    if target_os == "windows" {
        build.flag_if_supported("/std:c++17");
    } else {
        build
            .flag("-std=c++17")
            .flag("-fvisibility=hidden")
            .flag("-fvisibility-inlines-hidden");
    }

    // Emit the archive without cc's default link directive so we can control
    // `+whole-archive` explicitly and guarantee the linker sees every
    // `transcribe::debug::*` symbol before scanning `libtranscribe.a`.
    build.cargo_metadata(false);
    build.compile("minutes_transcribe_debug_noop");

    let out_dir = std::env::var("OUT_DIR").expect("OUT_DIR set by cargo");
    println!("cargo:rustc-link-search=native={out_dir}");
    println!("cargo:rustc-link-lib=static:+whole-archive=minutes_transcribe_debug_noop");

    if target_os == "linux" {
        println!("cargo:rustc-cdylib-link-arg=-Wl,--exclude-libs,ALL");
    }
}

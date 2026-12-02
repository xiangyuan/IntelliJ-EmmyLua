fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    #[cfg(feature = "test-lua")]
    build_test_lua();
}

/// Builds the vendored Lua 5.4.1 (configured with LUA_IDSIZE=120)
/// plus a tiny C probe that reports the real `lua_Debug` layout, so tests can compare it with
/// the hand-written Rust definition.
#[cfg(feature = "test-lua")]
fn build_test_lua() {
    use std::path::Path;

    let src = Path::new("vendor/lua-5.4.1/src");
    println!("cargo:rerun-if-changed={}", src.display());
    println!("cargo:rerun-if-changed=tests/c/layout.c");

    let mut files: Vec<_> = std::fs::read_dir(src)
        .expect("vendor/lua-5.4.1/src missing")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().map_or(false, |e| e == "c"))
        .collect();
    files.sort();

    let mut build = cc::Build::new();
    build
        .files(files)
        .file("tests/c/layout.c")
        .include(src)
        .warnings(false)
        .opt_level(2);
    if cfg!(target_os = "macos") || cfg!(target_os = "linux") {
        build.define("LUA_USE_POSIX", None);
    }
    build.compile("lua54_test");
}

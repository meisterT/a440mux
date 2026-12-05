use std::env;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-env-changed=LIBGHOSTTY_VT_LIB_DIR");
    println!("cargo:rerun-if-env-changed=LIBGHOSTTY_VT_STATIC");

    let lib_dir = env::var("LIBGHOSTTY_VT_LIB_DIR")
        .ok()
        .map(PathBuf::from)
        .filter(|p| p.exists())
        .or_else(|| {
            let home = env::var("HOME").ok()?;
            let candidate = PathBuf::from(home).join("ghostty/zig-out/lib");
            candidate.exists().then_some(candidate)
        })
        .or_else(|| {
            let candidate = PathBuf::from("/usr/local/lib");
            candidate
                .join("libghostty-vt.so")
                .exists()
                .then_some(candidate)
        });

    if let Some(dir) = &lib_dir {
        println!("cargo:rustc-link-search=native={}", dir.display());
    }

    let use_static = env::var("LIBGHOSTTY_VT_STATIC")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);

    if use_static {
        println!("cargo:rustc-link-lib=static=ghostty-vt");
    } else {
        println!("cargo:rustc-link-lib=dylib=ghostty-vt");
        if let Some(dir) = &lib_dir {
            println!("cargo:rustc-link-arg=-Wl,-rpath,{}", dir.display());
        }
    }
}

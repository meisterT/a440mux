use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Exported only by the stable API (libghostty-vt >= 1.0).
const V1_SYMBOL: &str = "ghostty_key_encoder_set_from_terminal";
/// Its pre-1.0 predecessor.
const LEGACY_SYMBOL: &str = "ghostty_key_encoder_setopt_from_terminal";

const SYSTEM_LIB_DIRS: [&str; 6] = [
    "/usr/lib",
    "/usr/lib64",
    "/lib",
    "/lib64",
    "/usr/lib/x86_64-linux-gnu",
    "/usr/lib/aarch64-linux-gnu",
];

fn pkg_config_output(args: &[&str]) -> Option<String> {
    let out = Command::new("pkg-config").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Pick the bindings that match the library in `dirs`.
///
/// This inspects the exported symbols instead of the version number: calling through the wrong
/// bindings would corrupt memory, and the symbols are what we actually depend on.
fn select_api(dirs: &[PathBuf], use_static: bool) {
    let names: &[&str] = if use_static {
        &["libghostty-vt.a"]
    } else {
        &["libghostty-vt.so", "libghostty-vt.a"]
    };
    let Some(lib) = dirs
        .iter()
        .flat_map(|dir| names.iter().map(move |name| dir.join(name)))
        .find(|path| path.exists())
    else {
        // Leave it to the linker: with the wrong API it fails on a missing symbol.
        println!("cargo:warning=could not locate libghostty-vt to detect its API; assuming >= 1.0");
        return;
    };
    println!("cargo:rerun-if-changed={}", lib.display());
    // Cargo only compares timestamps, and an installed library is often older than our last build.
    // The versioned file behind the symlink goes away on an upgrade, which Cargo does notice.
    if let Ok(real) = lib.canonicalize() {
        println!("cargo:rerun-if-changed={}", real.display());
    }
    if exports(&lib, V1_SYMBOL) {
        return;
    }
    if exports(&lib, LEGACY_SYMBOL) {
        println!("cargo:rustc-cfg=ghostty_vt_legacy");
        return;
    }
    panic!(
        "{} has neither the libghostty-vt 1.x API nor the supported pre-1.0 one \
         (no {V1_SYMBOL} or {LEGACY_SYMBOL})",
        lib.display()
    );
}

/// Whether the library's string table contains exactly `symbol` (symbol names are NUL-terminated).
fn exports(lib: &Path, symbol: &str) -> bool {
    let bytes = std::fs::read(lib).unwrap_or_else(|e| panic!("cannot read {}: {e}", lib.display()));
    let needle = [b"\0", symbol.as_bytes(), b"\0"].concat();
    bytes.windows(needle.len()).any(|w| w == needle)
}

fn try_pkg_config(use_static: bool) -> bool {
    let pkg = if use_static && pkg_config_output(&["--exists", "libghostty-vt-static"]).is_some() {
        "libghostty-vt-static"
    } else if pkg_config_output(&["--exists", "libghostty-vt"]).is_some() {
        "libghostty-vt"
    } else {
        return false;
    };

    let libdir = pkg_config_output(&["--variable=libdir", pkg]).filter(|dir| !dir.is_empty());
    match &libdir {
        Some(dir) => select_api(&[PathBuf::from(dir)], use_static),
        None => select_api(&SYSTEM_LIB_DIRS.map(PathBuf::from), use_static),
    }
    if let Some(libdir) = libdir {
        println!("cargo:rustc-link-search=native={libdir}");
        if !use_static && !SYSTEM_LIB_DIRS.contains(&libdir.as_str()) {
            println!("cargo:rustc-link-arg=-Wl,-rpath,{libdir}");
        }
    }

    if use_static {
        println!("cargo:rustc-link-lib=static=ghostty-vt");
        if let Some(libs) = pkg_config_output(&["--libs-only-l", "--static", pkg]) {
            for flag in libs.split_whitespace() {
                if let Some(lib) = flag.strip_prefix("-l")
                    && lib != "ghostty-vt"
                {
                    println!("cargo:rustc-link-lib={lib}");
                }
            }
        }
    } else {
        println!("cargo:rustc-link-lib=dylib=ghostty-vt");
    }

    true
}

fn main() {
    println!("cargo:rerun-if-env-changed=LIBGHOSTTY_VT_LIB_DIR");
    println!("cargo:rerun-if-env-changed=LIBGHOSTTY_VT_STATIC");
    println!("cargo:rerun-if-env-changed=PKG_CONFIG_PATH");
    println!("cargo:rustc-check-cfg=cfg(ghostty_vt_legacy)");

    let use_static = env::var("LIBGHOSTTY_VT_STATIC")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);

    let explicit_dir = env::var("LIBGHOSTTY_VT_LIB_DIR")
        .ok()
        .map(PathBuf::from)
        .filter(|p| p.exists());

    if explicit_dir.is_none() && try_pkg_config(use_static) {
        return;
    }

    let lib_dir = explicit_dir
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

    match &lib_dir {
        Some(dir) => select_api(std::slice::from_ref(dir), use_static),
        None => select_api(&SYSTEM_LIB_DIRS.map(PathBuf::from), use_static),
    }

    if let Some(dir) = &lib_dir {
        println!("cargo:rustc-link-search=native={}", dir.display());
    }

    if use_static {
        println!("cargo:rustc-link-lib=static=ghostty-vt");
    } else {
        println!("cargo:rustc-link-lib=dylib=ghostty-vt");
        if let Some(dir) = &lib_dir {
            println!("cargo:rustc-link-arg=-Wl,-rpath,{}", dir.display());
        }
    }
}

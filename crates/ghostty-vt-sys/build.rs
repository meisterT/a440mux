use std::env;
use std::path::PathBuf;
use std::process::Command;

const MIN_VERSION: &str = "1.0.0";

fn pkg_config_output(args: &[&str]) -> Option<String> {
    let out = Command::new("pkg-config").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn is_system_lib_dir(dir: &str) -> bool {
    matches!(
        dir,
        "/usr/lib"
            | "/usr/lib64"
            | "/lib"
            | "/lib64"
            | "/usr/lib/x86_64-linux-gnu"
            | "/usr/lib/aarch64-linux-gnu"
    )
}

fn try_pkg_config(use_static: bool) -> bool {
    let pkg = if use_static && pkg_config_output(&["--exists", "libghostty-vt-static"]).is_some() {
        "libghostty-vt-static"
    } else if pkg_config_output(&["--exists", "libghostty-vt"]).is_some() {
        "libghostty-vt"
    } else {
        return false;
    };

    if pkg_config_output(&[&format!("--atleast-version={MIN_VERSION}"), pkg]).is_none() {
        let found = pkg_config_output(&["--modversion", pkg]).unwrap_or_else(|| "unknown".into());
        panic!(
            "found {pkg} {found} via pkg-config, but a440mux requires libghostty-vt >= {MIN_VERSION}"
        );
    }

    if let Some(libdir) = pkg_config_output(&["--variable=libdir", pkg])
        && !libdir.is_empty()
    {
        println!("cargo:rustc-link-search=native={libdir}");
        if !use_static && !is_system_lib_dir(&libdir) {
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

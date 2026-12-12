use std::env;
use std::path::PathBuf;
use std::process::Command;

fn pkg_config_libdir() -> Option<Option<PathBuf>> {
    let ok = Command::new("pkg-config")
        .args(["--atleast-version=1.0.0", "libghostty-vt"])
        .status()
        .ok()?
        .success();
    if !ok {
        return None;
    }
    let out = Command::new("pkg-config")
        .args(["--variable=libdir", "libghostty-vt"])
        .output()
        .ok()?;
    if !out.status.success() {
        return Some(None);
    }
    let dir = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let is_system = matches!(
        dir.as_str(),
        "" | "/usr/lib"
            | "/usr/lib64"
            | "/lib"
            | "/lib64"
            | "/usr/lib/x86_64-linux-gnu"
            | "/usr/lib/aarch64-linux-gnu"
    );
    Some((!is_system).then(|| PathBuf::from(dir)))
}

fn main() {
    println!("cargo:rerun-if-env-changed=LIBGHOSTTY_VT_LIB_DIR");
    println!("cargo:rerun-if-env-changed=LIBGHOSTTY_VT_STATIC");
    println!("cargo:rerun-if-env-changed=PKG_CONFIG_PATH");
    if env::var("LIBGHOSTTY_VT_STATIC")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
    {
        return;
    }
    let explicit_dir = env::var("LIBGHOSTTY_VT_LIB_DIR")
        .ok()
        .map(PathBuf::from)
        .filter(|p| p.exists());

    let rpath_dir = if explicit_dir.is_some() {
        explicit_dir
    } else if let Some(pc_dir) = pkg_config_libdir() {
        pc_dir
    } else {
        env::var("HOME")
            .ok()
            .map(|h| PathBuf::from(h).join("ghostty/zig-out/lib"))
            .filter(|p| p.exists())
            .or_else(|| {
                let candidate = PathBuf::from("/usr/local/lib");
                candidate
                    .join("libghostty-vt.so")
                    .exists()
                    .then_some(candidate)
            })
    };

    if let Some(dir) = rpath_dir {
        println!("cargo:rustc-link-arg=-Wl,-rpath,{}", dir.display());
    }
}

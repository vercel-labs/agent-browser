use flate2::{write::DeflateEncoder, Compression};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

const DASHBOARD_OUT: &str = "../packages/dashboard/out";
const DASHBOARD_PLACEHOLDER: &str = "<!DOCTYPE html><html><body><p>Dashboard not built. Run: cd packages/dashboard &amp;&amp; pnpm build</p></body></html>\n";

/// Ensure `packages/dashboard/out/` exists so `rust-embed` doesn't fail during
/// Rust-only dev builds where the dashboard hasn't been built. The placeholder
/// `index.html` is only written when the directory is completely absent, and
/// every build that embeds it warns.
fn ensure_dashboard_dir() {
    let dashboard_out = Path::new(DASHBOARD_OUT);
    let index = dashboard_out.join("index.html");
    println!("cargo:rerun-if-changed={DASHBOARD_OUT}");
    if !index.exists() {
        let _ = fs::create_dir_all(dashboard_out);
        let _ = fs::write(&index, DASHBOARD_PLACEHOLDER);
    }
    if fs::read_to_string(&index).is_ok_and(|html| html == DASHBOARD_PLACEHOLDER) {
        println!(
            "cargo:warning=packages/dashboard/out is not built, so the binary embeds a placeholder instead of the dashboard. Build from source with `pnpm run build:source`."
        );
    }
}

fn deflate(source: &Path, destination: &Path) -> io::Result<()> {
    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::best());
    encoder.write_all(&fs::read(source)?)?;
    fs::write(destination, encoder.finish()?)
}

fn main() -> io::Result<()> {
    ensure_dashboard_dir();
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    for script in ["a11y/axe.min.js", "react/installHook.js"] {
        let source = Path::new("src/native").join(script);
        println!("cargo:rerun-if-changed={}", source.display());
        deflate(&source, &out.join(source.file_name().unwrap()))?;
    }

    // Cargo reuses OUT_DIR. Drop chunks removed by the latest dashboard build.
    let dashboard = out.join("dashboard");
    if dashboard.exists() {
        fs::remove_dir_all(&dashboard)?;
    }
    for entry in WalkDir::new(DASHBOARD_OUT) {
        let entry = entry?;
        if entry.file_type().is_file() {
            let dest = dashboard.join(entry.path().strip_prefix(DASHBOARD_OUT).unwrap());
            fs::create_dir_all(dest.parent().unwrap())?;
            deflate(entry.path(), &dest)?;
        }
    }
    Ok(())
}

use flate2::bufread::DeflateDecoder;
use std::io::Read;

fn inflate(data: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::new();
    DeflateDecoder::new(data)
        .read_to_end(&mut bytes)
        .expect("invalid embedded DEFLATE stream");
    bytes
}

pub(super) fn script(data: &[u8]) -> String {
    String::from_utf8(inflate(data)).expect("embedded script is not UTF-8")
}

// Keep live dashboard edits in debug builds. Tests exercise the compressed files.
#[derive(rust_embed::Embed)]
#[cfg_attr(
    all(debug_assertions, not(test)),
    folder = "../packages/dashboard/out/"
)]
#[cfg_attr(any(not(debug_assertions), test), folder = "$OUT_DIR/dashboard/")]
struct DashboardAssets;

pub(super) fn dashboard_file(key: &str) -> Option<Vec<u8>> {
    let file = DashboardAssets::get(key)?;
    #[cfg(all(debug_assertions, not(test)))]
    return Some(file.data.into_owned());
    #[cfg(any(not(debug_assertions), test))]
    Some(inflate(&file.data))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dashboard_files_match_the_static_export() {
        let root =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../packages/dashboard/out");
        assert!(dashboard_file("index.html").is_some());
        for key in DashboardAssets::iter() {
            let original = std::fs::read(root.join(key.as_ref())).unwrap();
            assert!(dashboard_file(&key).unwrap() == original, "{key}");
        }
    }

    #[test]
    fn react_hook_matches_vendored_script() {
        assert!(
            crate::native::react::INSTALL_HOOK_JS.as_str() == include_str!("react/installHook.js")
        );
    }
}

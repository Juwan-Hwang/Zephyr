//! Identity means that the caller keeps the original source, including comments,
//! anchors, Unicode and line endings. No serialization is involved.
use zephyr_kernel::{render::Severity, Canonical, Kernel, Platform, RenderInput, Rendered};

#[test]
fn all_desktop_fixtures_and_plain_nodes_keep_their_source() -> std::io::Result<()> {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../apps/desktop/src-tauri/src/core/testdata");
    for entry in std::fs::read_dir(root)? {
        let text = std::fs::read_to_string(entry?.path())?;
        assert_identity(&text, 0);
    }
    for kind in ["ss", "vmess", "future-protocol"] {
        for name in ["中文", "naive", "x-origin", "x-native", "x-variants"] {
            let text = format!("# header\r\nproxies: [{{name: {name}, type: {kind}}}]\r\n");
            assert_identity(&text, 0);
        }
    }
    Ok(())
}

fn assert_identity(text: &str, expected: usize) {
    let Rendered::Identity { report } = Kernel::default().render(&RenderInput {
        canonical: Canonical::Text(text),
        platform: Platform::current(),
    });
    assert_eq!(report.diagnostics.len(), expected);
    assert!(report
        .diagnostics
        .iter()
        .all(|d| d.severity == Severity::Info));
}

#[test]
fn extensions_are_only_reported() {
    assert_identity(
        "proxies: [{name: one, type: NAIVE, x-origin: custom}, {type: x-native}]",
        3,
    );
}

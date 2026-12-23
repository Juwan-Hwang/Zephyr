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
    let rendered = Kernel::default().render(&RenderInput {
        canonical: Canonical::Text(text),
        platform: Platform::current(),
    });
    assert!(matches!(&rendered, Rendered::Identity { .. }));
    let Rendered::Identity { report } = rendered else {
        return;
    };
    assert_eq!(report.diagnostics.len(), expected);
    assert!(report
        .diagnostics
        .iter()
        .all(|d| d.severity == Severity::Info));
}

#[test]
fn safe_extensions_produce_a_derived_config() -> std::io::Result<()> {
    let rendered = Kernel::default().render(&RenderInput {
        canonical: Canonical::Text(
            "proxies: [{name: one, type: ss, server: 127.0.0.1, port: 443, x-origin: custom}]",
        ),
        platform: Platform::current(),
    });
    assert!(matches!(&rendered, Rendered::Derived { .. }));
    let Rendered::Derived { bytes, report, .. } = rendered else {
        return Ok(());
    };
    let output = std::str::from_utf8(&bytes).map_err(std::io::Error::other)?;
    assert!(!output.contains("x-origin"));
    assert!(report
        .diagnostics
        .iter()
        .all(|diagnostic| diagnostic.severity == Severity::Info));
    Ok(())
}

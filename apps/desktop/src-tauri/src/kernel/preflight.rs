//! Final hand-off of the canonical config. Only this module constructs a
//! checked source. Mihomo validates it in the existing startup check or PUT.
use zephyr_kernel::{
    Canonical, Kernel, Platform, ReloadSource, RenderInput, RenderReport, Rendered,
};

pub(crate) struct CheckedConfig<'a>(ReloadSource<'a>);

impl<'a> CheckedConfig<'a> {
    pub(super) const fn source(self) -> ReloadSource<'a> {
        self.0
    }
}

pub(crate) struct Preflight;

impl Preflight {
    /// Startup keeps the original bytes and the existing secure file writer.
    pub(crate) fn startup(text: &str) -> (&str, RenderReport) {
        (text, Self::inspect(Canonical::Text(text)))
    }

    /// Use the caller's in-memory candidate so an identity render never rereads
    /// the file. A missing preview still lets the kernel report a file error.
    pub(crate) fn run<'a>(
        source: ReloadSource<'a>,
        canonical: Canonical<'_>,
    ) -> (CheckedConfig<'a>, RenderReport) {
        (CheckedConfig(source), Self::inspect(canonical))
    }

    fn inspect(canonical: Canonical<'_>) -> RenderReport {
        let Rendered::Identity { report } = Kernel::default().render(&RenderInput {
            canonical,
            platform: Platform::current(),
        });
        if !report.diagnostics.is_empty() {
            // Never log node names or config contents.
            crate::emit_info!(
                Core,
                CORE_CONFIG_EXTENSIONS,
                "Passing {} kernel config extensions through unchanged",
                report.diagnostics.len()
            );
        }
        report
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_preserves_borrowed_bytes_and_path() {
        let text = "# naive\r\nproxies: [{type: ss, name: 香港}]\r\n";
        assert!(std::ptr::eq(Preflight::startup(text).0, text));
        let path = std::path::Path::new("core/run_config.yaml");
        let file = ReloadSource::File(path);
        let (checked, _) = Preflight::run(file, Canonical::Text(text));
        assert_eq!(checked.source(), file);
        let inline = ReloadSource::Inline(text);
        let (checked, _) = Preflight::run(inline, Canonical::Text(text));
        assert_eq!(checked.source(), inline);
    }
}

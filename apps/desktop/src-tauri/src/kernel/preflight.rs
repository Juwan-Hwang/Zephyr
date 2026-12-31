//! Final hand-off of the canonical config. Only this module constructs a
//! checked source. Derived reloads are sent as the exact validated payload.
use std::borrow::Cow;
use zephyr_kernel::{
    Canonical, Kernel, Platform, ReloadSource, RenderInput, RenderReport, Rendered,
};

pub(crate) struct CheckedConfig<'a> {
    source: ReloadSource<'a>,
    rendered: Option<String>,
    #[cfg(target_os = "linux")]
    pub(super) opens_device: bool,
}

impl CheckedConfig<'_> {
    /// Transfer the exact projected payload to the confirmation record only
    /// after the transport has taken its copy of the request.
    pub(crate) fn into_projection(self) -> Option<String> {
        self.rendered
    }

    pub(super) fn projected_dns(&self) -> Result<Option<super::state::EffectiveDns>, String> {
        self.rendered
            .as_deref()
            .map(|text| {
                let yaml = serde_yaml::from_str(text)
                    .map_err(|_parse| "Cannot verify projected DNS settings")?;
                #[cfg(any(windows, target_os = "macos"))]
                super::reload::require_closed_device(&yaml)?;
                Ok(super::state::EffectiveDns::read(&yaml, false))
            })
            .transpose()
    }

    pub(super) fn source(&self) -> ReloadSource<'_> {
        self.rendered
            .as_deref()
            .map_or(self.source, ReloadSource::Inline)
    }
}

pub(crate) struct Preflight;

impl Preflight {
    /// Preserve identity bytes and return projected bytes for the managed file.
    pub(crate) fn startup(text: &str) -> Result<(Cow<'_, str>, RenderReport), String> {
        match Self::render(Canonical::Text(text))? {
            (None, report) => Ok((Cow::Borrowed(text), report)),
            (Some(rendered), report) => Ok((Cow::Owned(rendered), report)),
        }
    }

    /// Render from the caller's in-memory candidate, never by rereading a file.
    pub(crate) fn run<'a>(
        source: ReloadSource<'a>,
        canonical: Canonical<'_>,
    ) -> Result<(CheckedConfig<'a>, RenderReport), String> {
        let (rendered, report) = Self::render(canonical)?;
        #[cfg(target_os = "linux")]
        let opens_device = match rendered.as_deref().map_or(canonical, Canonical::Text) {
            Canonical::Text(text) => super::guard::opens_device(text)?,
            Canonical::Parsed(yaml) => super::reload::require_closed_device(yaml).is_err(),
        };
        Ok((
            CheckedConfig {
                source,
                rendered,
                #[cfg(target_os = "linux")]
                opens_device,
            },
            report,
        ))
    }

    fn render(canonical: Canonical<'_>) -> Result<(Option<String>, RenderReport), String> {
        let rendered = Kernel::default().render(&RenderInput {
            canonical,
            platform: Platform::current(),
        });
        let (bytes, report) = match rendered {
            Rendered::Identity { report } => (None, report),
            Rendered::Derived { bytes, report, .. } => (Some(bytes), report),
            Rendered::Blocked { .. } => {
                return Err("Kernel projection cannot preserve the source policy".to_owned());
            }
        };
        let derived = bytes
            .map(String::from_utf8)
            .transpose()
            .map_err(|_invalid_utf8| "Kernel projection produced invalid UTF-8".to_owned())?;
        if !report.diagnostics.is_empty() {
            // Never log node names or config contents.
            crate::emit_info!(
                Core,
                CORE_CONFIG_EXTENSIONS,
                "Prepared {} kernel config projection diagnostics",
                report.diagnostics.len()
            );
        }
        Ok((derived, report))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn reload_cannot_bypass_disconnect_policy_with_inherited_or_ambiguous_tun() -> Result<(), String>
    {
        for (text, opens) in [
            ("mode: rule", false),
            ("tun: {enable: false}", false),
            ("<<: {tun: {enable: true}}", true),
            ("tun: {enable: 'true'}", true),
        ] {
            let (checked, _) = Preflight::run(ReloadSource::Inline(text), Canonical::Text(text))?;
            assert_eq!(checked.opens_device, opens);
        }
        Ok(())
    }

    #[test]
    fn identity_preserves_borrowed_bytes_and_path() -> Result<(), String> {
        let text = "# naive\r\nproxies: [{type: ss, name: 香港}]\r\n";
        assert!(std::ptr::eq(Preflight::startup(text)?.0.as_ref(), text));
        let path = std::path::Path::new("core/run_config.yaml");
        let file = ReloadSource::File(path);
        let (checked, _) = Preflight::run(file, Canonical::Text(text))?;
        assert_eq!(checked.source(), file);
        let inline = ReloadSource::Inline(text);
        let (checked, _) = Preflight::run(inline, Canonical::Text(text))?;
        assert_eq!(checked.source(), inline);
        Ok(())
    }

    #[test]
    fn startup_uses_the_projected_payload() -> Result<(), String> {
        let text =
            "proxies: [{name: one, type: ss, server: 127.0.0.1, port: 443, x-origin: custom}]";
        let (candidate, report) = Preflight::startup(text)?;
        if candidate.contains("x-origin")
            || report.diagnostics.is_empty()
            || matches!(candidate, Cow::Borrowed(_))
        {
            return Err("startup projection was not prepared".to_owned());
        }
        Ok(())
    }

    #[test]
    fn derived_reload_uses_the_validated_payload() -> Result<(), String> {
        let source = ReloadSource::File(std::path::Path::new("core/run_config.yaml"));
        let text =
            "proxies: [{name: one, type: ss, server: 127.0.0.1, port: 443, x-origin: custom}]";
        let (checked, report) = Preflight::run(source, Canonical::Text(text))?;
        let ReloadSource::Inline(payload) = checked.source() else {
            return Err("expected projected inline payload".to_owned());
        };
        if payload.contains("x-origin") || report.diagnostics.is_empty() {
            return Err("projection was not validated and stripped".to_owned());
        }
        Ok(())
    }
}

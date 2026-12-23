//! Kernel metadata for the active desktop session. The command never runs a
//! child, reads a profile or returns raw diagnostics or controller credentials.
use super::state::RunRef;
use crate::core_manager::{CoreData, CoreState};
use serde::Serialize;
use zephyr_kernel::{Kernel, KernelCaps, KernelKind, KernelSelection};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct KernelInfo {
    kind: KernelKind,
    display_name: &'static str,
    default: KernelSelection,
    profile_override: Option<KernelKind>,
    run: Option<RunRef>,
    /// The bundled version is not proof of the installed version.
    version: Option<String>,
    caps: KernelCaps,
    runtime_unconfirmed: bool,
    diagnostic_count: Option<usize>,
}

impl KernelInfo {
    fn snapshot(core: &CoreData) -> Self {
        let kernel = Kernel::default();
        Self {
            kind: core.kernel(),
            display_name: kernel.descriptor().display_name,
            default: KernelSelection::MIHOMO,
            profile_override: None,
            run: core.run_ref(),
            version: None,
            caps: zephyr_kernel::Mihomo::default().static_caps(),
            runtime_unconfirmed: core.runtime_reload_unconfirmed(),
            diagnostic_count: core.applied().map(|config| config.report.diagnostics.len()),
        }
    }
}

#[tauri::command]
#[allow(clippy::needless_pass_by_value)] // Tauri injects State by value.
pub(crate) fn get_kernel_info(state: tauri::State<'_, CoreState>) -> Result<KernelInfo, String> {
    let core = state
        .0
        .lock()
        .map_err(|_error| "Kernel state unavailable")?;
    Ok(KernelInfo::snapshot(&core))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn info_only_includes_confirmed_metadata() -> Result<(), serde_json::Error> {
        let mut core = CoreData::new();
        let initial = KernelInfo::snapshot(&core);
        assert_eq!(initial.kind, KernelKind::Mihomo);
        assert_eq!(
            initial.caps.control,
            zephyr_kernel::ControlDialect::ClashMihomo
        );
        assert_eq!(
            initial.caps.group_kinds,
            &[
                zephyr_kernel::GroupKind::Select,
                zephyr_kernel::GroupKind::UrlTest,
                zephyr_kernel::GroupKind::Fallback,
                zephyr_kernel::GroupKind::LoadBalance,
            ]
        );
        assert!(initial.version.is_none());
        assert!(initial.run.is_none());
        core.set_started_at(Some(std::time::Instant::now()));
        core.set_last_secret("private-token".to_owned());
        core.set_confirmed_runtime_config(Some("private-config".to_owned()));
        let live = KernelInfo::snapshot(&core);
        assert_eq!(live.run, core.run_ref());
        assert_eq!(live.diagnostic_count, Some(0));
        assert!(!serde_json::to_string(&live)?.contains("private-"));
        core.mark_runtime_reload_unconfirmed();
        let lost = KernelInfo::snapshot(&core);
        assert!(lost.runtime_unconfirmed);
        assert!(lost.run.is_none());
        assert!(lost.diagnostic_count.is_none());
        Ok(())
    }
}

// ===========================================================================
// tray_tests.rs — Golden (snapshot) tests for tray proxy-env formatting
// ===========================================================================
//
// Tests the pure function `format_proxy_env` which generates shell-specific
// proxy environment variable export commands for 5 shell formats:
//   - bash (default, with lowercase + uppercase for Linux/macOS compat)
//   - fish (with lowercase + uppercase)
//   - cmd (Windows-only, case-insensitive — single set only)
//   - powershell (cross-platform, with lowercase + uppercase for macOS/Linux compat)
//   - nushell (cross-platform, with lowercase + uppercase for macOS/Linux compat)
//
// This file is included from tray.rs via:
//   #[cfg(test)]
//   #[path = "tray_tests.rs"]
//   mod tray_tests;

#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::panic
)]
mod tests {
    use super::super::{format_proxy_env, resolve_proxy_format, tun_item_state, TrayTun};
    use crate::core_manager::core::{ProxyEndpoint, ProxyScheme};

    #[test]
    fn tray_distinguishes_active_family_from_installed_preview_targets() {
        use crate::kernel::{commands::TrayFamilies, install::Installations, state::RunRef};
        use zephyr_kernel::KernelKind::{Mihomo, SingBox, Xray};
        let installed = Installations::default();
        let families = TrayFamilies {
            run: RunRef::new(2, 1),
            active: Xray,
            targets: vec![Xray, SingBox, Mihomo],
            has_controller: false,
        };
        assert_eq!(
            super::super::kernel_choices(&families, &installed).collect::<Vec<_>>(),
            [Xray, Mihomo]
        );
    }

    #[test]
    fn kernel_preview_menu_ids_only_select_a_family() {
        use super::super::kernel_preview_kind;
        for kind in zephyr_kernel::KernelKind::ALL {
            let id = format!("kernel_preview_{}", kind.id());
            assert_eq!(kernel_preview_kind(&id), Some(kind));
            assert_eq!(kernel_preview_kind(&format!("sub_{id}")), None);
            assert_eq!(kernel_preview_kind(&format!("{id}_apply")), None);
        }
    }

    #[test]
    fn tun_menu_never_guesses_a_pending_patch_from_stale_preferences() {
        use crate::core_manager::core::CoreData;
        for saved in [false, true] {
            let shown = |tun: TrayTun| tun.resolve(|| Some(!saved), || saved);
            assert_eq!(shown(TrayTun::Stopped), Some(saved));
            assert_eq!(shown(TrayTun::Running), Some(!saved));
            for value in [None, Some(false), Some(true)] {
                assert_eq!(shown(TrayTun::Patched(value)), value);
            }
            let mut core = CoreData::new();
            core.mark_runtime_reload_unconfirmed();
            assert_eq!(shown(TrayTun::snapshot(&core, true)), None);
            assert_eq!(shown(TrayTun::snapshot(&core, false)), Some(saved));
        }
        assert_eq!(tun_item_state("TUN", None), ("? TUN".to_owned(), false));
        for (actual, label) in [(false, "○ TUN"), (true, "● TUN")] {
            let confirmed = TrayTun::Patched(Some(actual)).resolve(|| None, || actual);
            assert_eq!(tun_item_state("TUN", confirmed), (label.to_owned(), true));
        }
    }

    /// The listener these snapshots describe: an HTTP mixed-port endpoint.
    const HTTP_ENDPOINT: ProxyEndpoint = ProxyEndpoint {
        port: 7890,
        scheme: ProxyScheme::Http,
    };

    // ========================================================================
    // Shell format snapshot tests
    // ========================================================================

    #[test]
    fn format_proxy_env_bash() {
        insta::assert_snapshot!(format_proxy_env("bash", HTTP_ENDPOINT));
    }

    #[test]
    fn format_proxy_env_unknown_format() {
        insta::assert_snapshot!(format_proxy_env("unknown", HTTP_ENDPOINT));
    }

    #[test]
    fn format_proxy_env_fish() {
        insta::assert_snapshot!(format_proxy_env("fish", HTTP_ENDPOINT));
    }

    #[test]
    fn format_proxy_env_cmd() {
        insta::assert_snapshot!(format_proxy_env("cmd", HTTP_ENDPOINT));
    }

    #[test]
    fn format_proxy_env_powershell() {
        insta::assert_snapshot!(format_proxy_env("powershell", HTTP_ENDPOINT));
    }

    #[test]
    fn format_proxy_env_nushell() {
        insta::assert_snapshot!(format_proxy_env("nushell", HTTP_ENDPOINT));
    }

    #[test]
    fn format_proxy_env_mixed_case() {
        insta::assert_snapshot!(format_proxy_env("PowerShell", HTTP_ENDPOINT));
    }

    // ========================================================================
    // Scheme is taken from the endpoint, not assumed to be HTTP
    // ========================================================================

    #[test]
    fn format_proxy_env_uses_endpoint_scheme() {
        // A configuration that exposes only `socks-port` has no HTTP listener.
        // Emitting `http://` for it hands the user a proxy that cannot connect,
        // so the SOCKS scheme has to survive into every variable.
        let socks = ProxyEndpoint {
            port: 7890,
            scheme: ProxyScheme::Socks5h,
        };
        let text = format_proxy_env("bash", socks);
        assert!(text.contains("socks5h://127.0.0.1:7890"), "got: {text}");
        assert!(
            !text.contains("http://127.0.0.1:7890"),
            "SOCKS endpoint must not be advertised as HTTP: {text}"
        );

        // The HTTP endpoint keeps producing `http://` on the same port, so the
        // two are distinguished by scheme alone.
        let http = format_proxy_env("bash", HTTP_ENDPOINT);
        assert!(http.contains("http://127.0.0.1:7890"), "got: {http}");
    }

    // ========================================================================
    // resolve_proxy_format: empty format falls back to platform default
    // ========================================================================

    #[test]
    fn resolve_proxy_format_empty_returns_platform_default() {
        // Empty string should resolve to platform-appropriate default.
        let resolved = resolve_proxy_format("");
        if cfg!(target_os = "windows") {
            assert_eq!(resolved, "powershell");
        } else {
            assert_eq!(resolved, "bash");
        }
    }

    #[test]
    fn resolve_proxy_format_non_empty_passes_through() {
        // Non-empty formats should pass through unchanged.
        assert_eq!(resolve_proxy_format("bash"), "bash");
        assert_eq!(resolve_proxy_format("powershell"), "powershell");
        assert_eq!(resolve_proxy_format("custom-format"), "custom-format");
    }
}

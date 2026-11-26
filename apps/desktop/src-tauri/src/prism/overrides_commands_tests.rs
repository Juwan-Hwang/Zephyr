// ===========================================================================
// overrides_commands_tests.rs — Golden (snapshot) tests for override templates
// ===========================================================================
//
// Tests `default_template_content` which returns the default template
// for JavaScript and PrismYaml override scripts. These templates are
// shown to users when creating new overrides, so format correctness matters.
//
// This file is included from prism/overrides_commands.rs via:
//   #[cfg(test)]
//   #[path = "overrides_commands_tests.rs"]
//   mod overrides_commands_tests;

#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::panic
)]
mod tests {
    use super::super::{
        check_write_mode, default_template_content, failed_apply_log, lost_by_failed_reload,
        sanitize_override_yaml, single_apply_reload_error, validate_override_url, OverrideExt,
    };

    #[test]
    fn validate_override_url_accepts_valid_http_https() {
        assert_eq!(
            validate_override_url("https://example.com/script.js").unwrap(),
            "https://example.com/script.js"
        );
        assert_eq!(
            validate_override_url("  http://example.org/rules.yaml  ").unwrap(),
            "http://example.org/rules.yaml"
        );
    }

    #[test]
    fn validate_override_url_rejects_invalid_schemes() {
        let err = validate_override_url("file:///etc/passwd").unwrap_err();
        assert!(
            err.contains("http:// or https://"),
            "unexpected error: {err}"
        );

        let err = validate_override_url("ftp://example.com/file").unwrap_err();
        assert!(
            err.contains("http:// or https://"),
            "unexpected error: {err}"
        );

        let err = validate_override_url("javascript:alert(1)").unwrap_err();
        assert!(
            err.contains("http:// or https://"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn validate_override_url_rejects_hostless_and_control_char_urls() {
        // These parse under WHATWG rules but the fetch path rejects them, so
        // accepting them here would store overrides that can never refresh.
        for bad in [
            "http:example.com/script.js",
            "http:///example.com/script.js",
            "https://example.com/scri\tpt.js",
            "https://exa\nmple.com/script.js",
        ] {
            assert!(validate_override_url(bad).is_err(), "should reject {bad:?}");
        }
        assert_eq!(
            validate_override_url("HTTP://example.com/script.js").unwrap(),
            "HTTP://example.com/script.js"
        );
    }

    #[test]
    fn validate_override_url_rejects_empty_or_oversized() {
        let err = validate_override_url("   ").unwrap_err();
        assert!(err.contains("cannot be empty"), "unexpected error: {err}");

        let long_url = format!("https://example.com/{}", "a".repeat(2040));
        let err = validate_override_url(&long_url).unwrap_err();
        assert!(
            err.contains("exceeds maximum length"),
            "unexpected error: {err}"
        );

        // Far oversized input is rejected on byte length without
        // scanning the whole string for a character count.
        let huge_url = format!("https://example.com/{}", "a".repeat(100_000));
        let err = validate_override_url(&huge_url).unwrap_err();
        assert!(
            err.contains("exceeds maximum length"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn sanitize_override_yaml_strips_dangerous_keys() {
        let dirty = r"
script: evil.js
external-controller-unix: /tmp/mihomo.sock
external-ui: /tmp/ui
proxy-providers:
  p1:
    type: http
    url: https://example.com/p1.yaml
    path: /etc/passwd
rules:
  $prepend:
    - DOMAIN,example.com,DIRECT
";
        let clean = sanitize_override_yaml(dirty).expect("should sanitize valid YAML");
        assert!(
            !clean.contains("script:"),
            "script key should be removed: {clean}"
        );
        assert!(
            !clean.contains("external-controller-unix:"),
            "external-controller key should be removed: {clean}"
        );
        assert!(
            !clean.contains("external-ui:"),
            "external-ui key should be removed: {clean}"
        );
        assert!(
            !clean.contains("/etc/passwd"),
            "provider path should be removed: {clean}"
        );
        assert!(
            clean.contains("example.com"),
            "rules should be preserved: {clean}"
        );
    }

    #[test]
    fn sanitize_override_yaml_preserves_clean_yaml() {
        let clean_yaml =
            "# Zephyr Prism Override\nrules:\n  $prepend:\n    - DOMAIN,example.com,DIRECT\n";
        assert_eq!(sanitize_override_yaml(clean_yaml).unwrap(), clean_yaml);
    }

    #[test]
    fn sanitize_override_yaml_rejects_invalid_yaml() {
        assert!(sanitize_override_yaml("rules: [unclosed").is_err());
    }

    #[test]
    fn js_template() {
        insta::assert_snapshot!(default_template_content(OverrideExt::Js));
    }

    #[test]
    fn prism_yaml_template() {
        insta::assert_snapshot!(default_template_content(OverrideExt::PrismYaml));
    }

    #[test]
    fn dry_run_with_save_only_is_refused() {
        assert!(check_write_mode(Some(true), Some(true)).is_err());
    }

    #[test]
    fn single_write_modes_are_allowed() {
        assert!(check_write_mode(None, None).is_ok());
        assert!(check_write_mode(Some(true), None).is_ok());
        assert!(check_write_mode(Some(false), Some(true)).is_ok());
        assert!(check_write_mode(Some(true), Some(false)).is_ok());
    }

    #[test]
    fn failed_final_reload_spares_live_prism_patches() {
        let mut changed = failed_apply_log("js-1".to_owned(), "JS".to_owned(), String::new());
        changed.success = true;
        changed.config_modified = true;
        changed.error = None;
        let mut prism = changed.clone();
        prism.script_id = "prism-1".to_owned();
        let mut unchanged = changed.clone();
        unchanged.config_modified = false;
        let failed = failed_apply_log("js-2".to_owned(), "JS 2".to_owned(), "boom".to_owned());
        let summary = failed_apply_log(String::new(), "hot-reload".to_owned(), String::new());

        let none = std::collections::HashSet::new();
        assert!(lost_by_failed_reload(&changed, &none));
        assert!(lost_by_failed_reload(&prism, &none));
        assert!(!lost_by_failed_reload(&unchanged, &none));
        assert!(!lost_by_failed_reload(&failed, &none));
        assert!(!lost_by_failed_reload(&summary, &none));

        let live: std::collections::HashSet<String> =
            std::iter::once("prism-1".to_owned()).collect();
        assert!(!lost_by_failed_reload(&prism, &live));
        assert!(lost_by_failed_reload(&changed, &live));
    }

    #[test]
    fn single_apply_reports_a_refused_reload() {
        assert_eq!(single_apply_reload_error(None), None);
        assert_eq!(single_apply_reload_error(Some(204)), None);
        let refused = single_apply_reload_error(Some(400)).unwrap();
        assert!(refused.contains("refused the reload (HTTP 400)"));
        assert!(refused.contains("next reload"));
        let unanswered = single_apply_reload_error(Some(0)).unwrap();
        assert!(unanswered.contains("did not answer the reload"));
        assert!(unanswered.contains("may already be live"));
        assert!(!unanswered.contains("next reload"));
    }

    #[test]
    fn inactive_scope_changes_only_rebuild_active_or_pending_removals() {
        use super::super::{inactive_update_needs_rebuild, OverrideItem, OverrideType};
        let mut item = OverrideItem::new(
            "Scoped".to_owned(),
            OverrideExt::PrismYaml,
            OverrideType::Local,
        );
        item.global = false;
        item.profile_ids = vec!["B.yaml".to_owned()];
        assert!(!inactive_update_needs_rebuild(&item, Some("A.yaml"), false));
        assert!(inactive_update_needs_rebuild(&item, Some("B.yaml"), false));
        assert!(inactive_update_needs_rebuild(&item, Some("A.yaml"), true));
        item.enabled = false;
        assert!(inactive_update_needs_rebuild(&item, Some("B.yaml"), true));
        assert!(!inactive_update_needs_rebuild(&item, Some("B.yaml"), false));
        item.pending_removal = true;
        // A previous unknown reload left the candidate patch absent. Apply All
        // must still rebuild the saved disable after the process restarts.
        assert!(inactive_update_needs_rebuild(&item, Some("B.yaml"), false));
    }

    #[test]
    fn only_definitively_refused_removals_restore_the_retry_trigger() {
        use super::super::removal_reload_needs_rollback;
        assert!(removal_reload_needs_rollback(true, false, false));
        assert!(!removal_reload_needs_rollback(true, true, false));
        assert!(!removal_reload_needs_rollback(true, false, true));
        assert!(!removal_reload_needs_rollback(false, false, false));
    }

    #[test]
    fn removing_the_last_inactive_patch_reports_a_rebuild_subject() {
        use super::super::{remove_inactive_patch_files, OverrideItem, OverrideType};
        use clash_prism_extension::{
            ApplyOptions, ApplyStatus, PrismEvent, PrismExtension, PrismHost,
        };
        use std::sync::{Arc, Mutex};

        struct TestHost {
            directory: std::path::PathBuf,
            candidate: Arc<Mutex<String>>,
            live: Arc<Mutex<String>>,
        }
        impl PrismHost for TestHost {
            fn read_running_config(&self) -> Result<String, String> {
                Ok(self.candidate.lock().unwrap().clone())
            }
            fn apply_config(&self, config: &str) -> Result<ApplyStatus, String> {
                *self.candidate.lock().unwrap() = config.to_owned();
                *self.live.lock().unwrap() = config.to_owned();
                Ok(ApplyStatus {
                    files_saved: true,
                    hot_reload_success: true,
                    message: String::new(),
                    restarted: false,
                })
            }
            fn get_prism_workspace(&self) -> Result<std::path::PathBuf, String> {
                Ok(self.directory.clone())
            }
            fn notify(&self, _event: PrismEvent) {}
        }

        let directory = tempfile::tempdir().unwrap();
        let base = "rules: ['MATCH,DIRECT']\n";
        let candidate = Arc::new(Mutex::new(base.to_owned()));
        let live = Arc::new(Mutex::new(base.to_owned()));
        let extension = PrismExtension::new(TestHost {
            directory: directory.path().to_path_buf(),
            candidate: Arc::clone(&candidate),
            live: Arc::clone(&live),
        });
        let mut inactive = OverrideItem::new(
            "Old rules".to_owned(),
            OverrideExt::PrismYaml,
            OverrideType::Local,
        );
        inactive.enabled = false;
        let path = directory.path().join(inactive.patch_filename());
        std::fs::write(&path, "rules: {$append: ['MATCH,REJECT']}").unwrap();
        extension.apply(ApplyOptions::default()).unwrap();
        assert!(live.lock().unwrap().contains("MATCH,REJECT"));
        let items = vec![inactive];
        let removed = remove_inactive_patch_files(directory.path(), &items, None).unwrap();
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].id, items[0].id);
        assert!(!path.exists());
        // Apply All publishes its clean profile base before compiling removal.
        // With no files left, apply must still reach the host and reload it.
        *candidate.lock().unwrap() = base.to_owned();
        let rebuilt = extension.apply(ApplyOptions::default()).unwrap();
        assert_eq!(rebuilt.stats.total_patches, 0);
        let active: serde_yaml::Value = serde_yaml::from_str(&live.lock().unwrap()).unwrap();
        assert_eq!(active["rules"].as_sequence().unwrap().len(), 1);
        assert_eq!(active["rules"][0], "MATCH,DIRECT");
        assert!(remove_inactive_patch_files(directory.path(), &items, None)
            .unwrap()
            .is_empty());
        let mut enabled = items[0].clone();
        enabled.enabled = true;
        std::fs::write(&path, "rules: []").unwrap();
        assert!(
            remove_inactive_patch_files(directory.path(), &[enabled], None)
                .unwrap()
                .is_empty()
        );
        assert!(path.exists());
    }
}

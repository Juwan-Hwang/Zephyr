//! The first response alone owns naming, quota and the subscription URL.
//! An optional second request can only contribute checked node edits.
use super::{normalize_subscription_content, subscription_body, DownloadSubOptions};
use std::{
    future::Future,
    time::{Duration, Instant},
};
use tauri::{AppHandle, Manager as _};
use zephyr_kernel::{
    canonical::graft::{Base, Issue},
    subscription::FetchPlan,
};

pub(super) type Answer = (Vec<u8>, String, String, Option<String>);

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Report {
    pub variants: usize,
    pub added: usize,
    pub verified_version: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<Warning>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Warning {
    Download,
    Deadline,
    UnsupportedBase,
    #[serde(untagged)]
    Graft(Issue),
}

pub(super) struct Subscription {
    pub content: String,
    pub parsed: bool,
    pub info: String,
    pub url: String,
    pub filename: Option<String>,
    pub report: Option<Report>,
}

/// Snapshot authorization and both UA choices exactly once. A name collision
/// while adding a profile never inherits another subscription's settings.
pub(super) fn plan(
    app: &AppHandle,
    safe_name: &str,
    options: DownloadSubOptions,
) -> Result<(FetchPlan, bool), String> {
    use super::super::crypto::{load_metadata_strict, metadata_for_config};
    let paths = super::ensure_app_storage(app)?;
    let meta = if options.overwrite {
        let file = zephyr_core::config::sanitizer::sanitize_config_file_name(super::profile_name(
            safe_name,
        ))
        .map_err(|e| e.to_string())?;
        let metadata = load_metadata_strict(&paths)?;
        metadata_for_config(&metadata, &paths.profiles_dir, &file).cloned()
    } else {
        None
    };
    let allow = if options.overwrite {
        meta.as_ref().is_some_and(|m| m.allow_private_network)
    } else {
        options.new_allow_private_network
    };
    let (default, federation, global) = {
        let state = app.state::<crate::SettingsState>();
        let guard = state
            .0
            .lock()
            .map_err(|_poison| "Cannot read subscription settings")?;
        (
            guard.kernel,
            guard.federation_enabled(),
            guard.subscription_user_agent.clone(),
        )
    };
    let first = meta
        .as_ref()
        .and_then(|m| m.user_agent.clone())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| options.user_agent.filter(|s| !s.trim().is_empty()))
        .or(global);
    let family = meta.as_ref().and_then(|m| m.kernel);
    let mode = meta.map_or_else(zephyr_kernel::subscription::FetchAs::default, |m| {
        m.fetch_as
    });
    let plan = FetchPlan::new(first, mode, default, family, federation, || {
        zephyr_kernel_install::VerifiedBuild::open(
            &paths.app_data_dir.join("kernels"),
            zephyr_kernel::KernelKind::SingBox,
        )
        .ok()
        .map(|build| build.identity().version.clone())
    });
    Ok((plan, allow))
}

pub(super) async fn fetch<'a, F>(
    plan: &'a FetchPlan,
    deadline: Instant,
    mut request: impl FnMut(Option<&'a str>, Instant) -> F + Send,
) -> Result<Subscription, String>
where
    F: Future<Output = Result<Answer, String>> + Send,
{
    let (bytes, info, url, filename) = request(plan.first(), deadline).await?;
    let original = plan.second().map(|_| bytes.clone());
    let want_second = original.is_some();
    let primary_kernel = plan.federated_primary();
    let (content, parsed, base) = tokio::task::spawn_blocking(move || {
        let body = subscription_body(bytes)?;
        if body.trim().is_empty() {
            return Err(concat!(
                "Subscription returned empty content. The subscription may have expired ",
                "or the server is unavailable."
            )
            .to_owned());
        }
        let (content, parsed) = normalize_subscription_content(body)?;
        let base = if parsed && want_second {
            Some(
                Base::parse(content.clone())
                    .map_err(|issue| issue.to_string())?
                    .with_federation(primary_kernel),
            )
        } else {
            None
        };
        Ok((content, parsed, base))
    })
    .await
    .map_err(|_error| "Cannot validate subscription")??;
    let mut primary = Subscription {
        content,
        parsed,
        info,
        url,
        filename,
        report: None,
    };
    let (Some(sfm), Some(first)) = (plan.second(), original) else {
        return Ok(primary);
    };
    let mut report = Report {
        variants: 0,
        added: 0,
        verified_version: sfm.installed,
        warning: None,
    };
    // Bound network, validation and merging together. A late worker only owns
    // private in-memory data and has no authority to save anything.
    let until = deadline
        .checked_sub(Duration::from_secs(3))
        .unwrap_or(deadline);
    let optional = async {
        let validated = base.ok_or(Warning::UnsupportedBase)?;
        if until <= Instant::now() {
            return Err(Warning::Deadline);
        }
        let (bytes, _, _, _) = request(Some(&sfm.user_agent), until)
            .await
            .map_err(|_error| Warning::Download)?;
        if bytes == first {
            return Ok(None);
        }
        tokio::task::spawn_blocking(move || {
            let raw = String::from_utf8(bytes).map_err(|_invalid| Issue::Secondary)?;
            // Only unwrap recognized Clash configs. Normalizing a native SFM
            // response to YAML here would lose its origin and native checks.
            let answer = if let Some(decoded) = super::try_decode_base64_content(&raw) {
                normalize_subscription_content(decoded)
                    .map_err(|_invalid| Issue::Secondary)?
                    .0
            } else {
                raw
            };
            validated.graft_variants(&answer).map(Some)
        })
        .await
        .map_err(|_error| Warning::Graft(Issue::Secondary))?
        .map_err(Warning::Graft)
    };
    match tokio::time::timeout_at(until.into(), optional).await {
        Ok(Ok(Some(graft))) => {
            primary.content = graft.text;
            report.variants = graft.variants;
            report.added = graft.added;
        }
        Ok(Ok(None)) => (),
        Ok(Err(issue)) => report.warning = Some(issue),
        Err(_timeout) => report.warning = Some(Warning::Deadline),
    }
    primary.report = Some(report);
    Ok(primary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::ready;
    use zephyr_kernel::{subscription::FetchAs, KernelSelection};

    const FIRST: &str =
        "# source\r\nproxies: [{name: a, type: http, server: a.test, port: 80}]\r\n";

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    #[test]
    fn federation_auto_uses_the_same_default_as_runtime_before_install() {
        for (stored, second) in [(None, true), (Some(true), true), (Some(false), false)] {
            let settings = crate::Settings {
                node_federation: stored,
                ..Default::default()
            };
            let plan = FetchPlan::new(
                None,
                FetchAs::default(),
                settings.kernel,
                None,
                settings.federation_enabled(),
                || None,
            );
            assert_eq!(plan.second().is_some(), second);
            assert_eq!(settings.to_global_prefs().node_federation, second);
        }
    }

    fn plan_for_tests() -> FetchPlan {
        FetchPlan::new(
            Some("profile".into()),
            FetchAs::ClashAndSingBox,
            KernelSelection::MIHOMO,
            None,
            false,
            || None,
        )
    }
    fn answer(text: &str, tag: &str) -> Answer {
        (
            text.as_bytes().to_vec(),
            tag.to_owned(),
            tag.to_owned(),
            Some(tag.to_owned()),
        )
    }
    #[tokio::test]
    async fn invalid_first_answer_cannot_be_replaced_by_a_second() {
        let mut count = 0;
        for bad in [
            "",
            "proxies: [bad",
            "proxies: [{name: a, type: http, server: a.test, port: 80, dialer-proxy: missing}]",
        ] {
            let result = fetch(
                &plan_for_tests(),
                Instant::now() + Duration::from_secs(10),
                |ua, _| {
                    count += 1;
                    assert_eq!(ua, Some("profile"));
                    ready(Ok(answer(bad, "bad")))
                },
            )
            .await;
            assert!(result.is_err());
        }
        assert_eq!(count, 3);
    }

    #[tokio::test]
    async fn serial_answers_keep_primary_metadata_and_redact_optional_errors() -> Result<(), String>
    {
        use base64::Engine as _;
        let encoded = base64::engine::general_purpose::STANDARD
            .encode("proxies: [{name: b, type: http, server: b.test, port: 80}]\n");
        for (second, warning, added) in [
            (Ok(answer(&encoded, "secret")), None, 1),
            (
                Err("429 https://host.test/secret".to_owned()),
                Some(Warning::Download),
                0,
            ),
            (
                Ok(answer("invalid", "secret")),
                Some(Warning::Graft(Issue::Secondary)),
                0,
            ),
            (Ok(answer(FIRST, "secret")), None, 0),
            (
                Ok(answer(
                    r#"{"outbounds":[{"type":"http","tag":"b","server":"b.test","server_port":80}]}"#,
                    "secret",
                )),
                None,
                1,
            ),
        ] {
            let mut count = 0;
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut optional = Some(second);
            let saved = fetch(&plan_for_tests(), deadline, |ua, until| {
                count += 1;
                if count == 1 {
                    assert_eq!(ua, Some("profile"));
                    assert_eq!(deadline, until);
                    ready(Ok(answer(FIRST, "first")))
                } else {
                    assert!(ua.is_some_and(|agent| agent.starts_with("SFM (")));
                    assert!(until < deadline);
                    ready(
                        optional
                            .take()
                            .ok_or_else(|| "extra request".to_owned())
                            .and_then(std::convert::identity),
                    )
                }
            })
            .await?;
            assert_eq!(count, 2);
            assert_eq!(saved.info, "first");
            assert_eq!(saved.url, "first");
            assert_eq!(saved.filename.as_deref(), Some("first"));
            let report = saved.report.ok_or("missing report")?;
            assert_eq!(report.warning, warning);
            assert_eq!(report.added, added);
            assert!(!serde_json::to_string(&report)
                .map_err(|e| e.to_string())?
                .contains("secret"));
            if added == 0 {
                assert_eq!(saved.content, FIRST);
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_short_budget_reserves_the_save_before_an_optional_call() -> Result<(), String> {
        let saved = fetch(
            &plan_for_tests(),
            Instant::now() + Duration::from_secs(1),
            |ua, _| {
                assert_eq!(ua, Some("profile"));
                ready(Ok(answer(FIRST, "first")))
            },
        )
        .await?;
        assert_eq!(
            saved.report.and_then(|r| r.warning),
            Some(Warning::Deadline)
        );
        assert_eq!(saved.content, FIRST);
        Ok(())
    }
}

//! Developer check of a confirmed injected profile. IPC carries only
//! the intent and a channel for the opaque cancellation ticket.
use super::{install, managed, providers, AppHandle, Base, CoreData, CoreState, Issue, Ready};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{path::PathBuf, sync::Arc};
use tauri::Manager as _;
use zephyr_kernel::{
    managed::{PrepareIssue, ProviderRef, RuleIssue, TranslationIssue},
    KernelKind,
};

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Intent {
    Check { kind: KernelKind },
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Blocked {
    State(Issue),
    UnsupportedTarget,
    Source,
    MissingPermission,
    Dependency,
    Translation,
    GroupExpansionLimit(usize),
    RepeatedAutomaticMember(usize),
    GroupUdpPolicy(usize),
    AmbiguousMember(usize),
    ProviderSizeLimit(ProviderRef),
    HostSizeLimit,
    Protection,
    RuleSet,
}

impl From<Issue> for Blocked {
    fn from(issue: Issue) -> Self {
        Self::State(issue)
    }
}

impl From<managed::Error> for Blocked {
    fn from(error: managed::Error) -> Self {
        use providers::{Failure, Issue as Problem};
        match error {
            managed::Error::State(issue) => Self::State(issue),
            managed::Error::Prepare(problem) => match problem {
                Problem::ProviderSizeLimit(at)
                | Problem::Rule(RuleIssue::ProviderSizeLimit(at))
                | Problem::Prepare(PrepareIssue::Rules(RuleIssue::ProviderSizeLimit(at))) => {
                    Self::ProviderSizeLimit(at)
                }
                Problem::Check => Self::State(Issue::Check),
                Problem::Worker => Self::State(Issue::Unavailable),
                Problem::Fetch(failure) => match failure {
                    Failure::Policy => Self::MissingPermission,
                    Failure::BodyLimit => Self::HostSizeLimit,
                    Failure::Busy => Self::State(Issue::Busy),
                    Failure::Cancelled => Self::State(Issue::Cancelled),
                    Failure::StaleRun => Self::State(Issue::Stale),
                    Failure::Expired => Self::State(Issue::Expired),
                    Failure::Invalid | Failure::Offline | Failure::Limit | Failure::File => {
                        Self::Dependency
                    }
                },
                Problem::Source(issue) | Problem::Prepare(PrepareIssue::Translate(issue)) => {
                    match issue {
                        TranslationIssue::GroupExpansionLimit(i) => Self::GroupExpansionLimit(i),
                        TranslationIssue::GroupUdpPolicy(i) => Self::GroupUdpPolicy(i),
                        TranslationIssue::RepeatedAutomaticMember(i) => {
                            Self::RepeatedAutomaticMember(i)
                        }
                        TranslationIssue::AmbiguousMember(i) => Self::AmbiguousMember(i),
                        TranslationIssue::ProviderSizeLimit(at) => Self::ProviderSizeLimit(at),
                        TranslationIssue::Provider => Self::Dependency,
                        TranslationIssue::InvalidSource => Self::Source,
                        TranslationIssue::MissingFeature(_)
                        | TranslationIssue::UnsupportedBuild
                        | TranslationIssue::AmbiguousName
                        | TranslationIssue::Native(_)
                        | TranslationIssue::InvalidOutput => Self::Translation,
                    }
                }
                Problem::Prepare(PrepareIssue::Unsupported) => Self::UnsupportedTarget,
                Problem::Prepare(PrepareIssue::Host(_)) | Problem::Audit(_) => Self::Protection,
                Problem::Prepare(PrepareIssue::Rules(_)) | Problem::Rule(_) => Self::RuleSet,
            },
        }
    }
}

struct Snapshot {
    profile: String,
    source: Arc<str>,
    port: u16,
    secret: String,
    revision: u64,
}

impl Snapshot {
    fn capture(core: &CoreData, base: Base) -> Result<Self, Issue> {
        base.require(Base::capture(core)?)?;
        let run = base.run.ok_or(Issue::Unconfirmed)?;
        // The retained document omits active DNS overlays. A check must
        // describe the effective policy, so reject partial snapshots.
        if core.dns_overlay_applied() || core.kernel() != KernelKind::Mihomo {
            return Err(Issue::Unconfirmed);
        }
        Ok(Self {
            profile: core
                .last_config_path()
                .filter(|v| !v.is_empty())
                .ok_or(Issue::Selection)?
                .to_owned(),
            source: Arc::from(core.confirmed_runtime_config().ok_or(Issue::Unconfirmed)?),
            port: core
                .last_port()
                .filter(|p| *p != 0)
                .ok_or(Issue::Unconfirmed)?,
            secret: core.last_secret().to_owned(),
            revision: run.apply,
        })
    }

    fn request(self, home: PathBuf) -> Result<managed::Request, Issue> {
        let yaml = serde_yaml::from_str(&self.source).map_err(|_error| Issue::Read)?;
        let speed = crate::speed_test::managed_speed_test(&yaml).map(|proof| providers::Speed {
            owner: proof.owner.to_owned(),
            username: proof.username.to_owned(),
            password: proof.password.to_owned(),
            port: proof.port,
        });
        Ok(managed::Request {
            intent: managed::Intent::Check,
            sequence: self.revision,
            selection_revision: None,
            source_revision: Sha256::digest(self.source.as_bytes()).into(),
            profile: self.profile,
            input: Arc::new(providers::Input {
                source: self.source,
                controller_port: self.port,
                secret: self.secret,
                speed,
                launch: providers::Launch::default(),
                approved_native_revision: None,
                selections: Vec::new(),
            }),
            home,
            files: Default::default(),
            private_urls: Default::default(),
            build: None,
        })
    }
}

// Always use a fresh authenticated loopback connection. Controller errors
// and malformed or oversized observations leave the preview unchecked.
pub(super) async fn read_selectors(port: u16, secret: &str) -> Option<Vec<u8>> {
    use crate::kernel::control::ClashApi;
    use std::time::Duration;
    if secret.is_empty() || port == 0 {
        return None;
    }
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(2))
        .build()
        .ok()?;
    let mut response = ClashApi::new(port, secret)
        .request(&client, &zephyr_kernel::ClashRequest::proxies())
        .send()
        .await
        .ok()?;
    if response.status() != reqwest::StatusCode::OK {
        return None;
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if body.len().checked_add(chunk.len())? > crate::core_manager::core::MAX_RESPONSE_SIZE {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    Some(body)
}

#[tauri::command]
pub(crate) async fn preflight_kernel(
    app: AppHandle,
    intent: Intent,
    on_started: tauri::ipc::Channel<String>,
) -> Result<Ready, Blocked> {
    install::developer_access().map_err(|_error| Issue::Unavailable)?;
    let Intent::Check { kind } = intent;
    if kind != super::NATIVE {
        return Err(Blocked::UnsupportedTarget);
    }
    let operation = managed::Operation::begin(&app)?;
    on_started
        .send(operation.ticket().to_string())
        .map_err(|_error| Issue::Cancelled)?;
    let base = operation.base;
    let active = operation.work.observer();
    let request = super::worker(move || {
        if !active() {
            return Err(Issue::Cancelled);
        }
        let state = app.state::<CoreState>();
        let core = state.0.lock().map_err(|_error| Issue::Unavailable)?;
        let snapshot = Snapshot::capture(&core, base)?;
        drop(core);
        let paths =
            crate::core_manager::resolve_app_paths(&app).map_err(|_error| Issue::Unavailable)?;
        snapshot.request(paths.core_dir)
    })
    .await?;
    operation.prepare(request, None).await.map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn controller_readback_is_authenticated_and_never_follows_redirects(
    ) -> Result<(), std::io::Error> {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        for status in ["200 OK", "302 Found", "401 Unauthorized"] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let port = listener.local_addr()?.port();
            let peer = async {
                let (mut stream, _) = listener.accept().await?;
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(stream.read_u8().await?);
                }
                let headers = String::from_utf8_lossy(&request).to_ascii_lowercase();
                assert!(headers.starts_with("get /proxies http/"));
                assert!(headers.contains("\r\nauthorization: bearer private\r\n"));
                stream.write_all(format!("HTTP/1.1 {status}\r\nLocation: /second\r\nContent-Length: 2\r\n\r\n{{}}").as_bytes()).await
            };
            let (sent, read) = tokio::join!(peer, read_selectors(port, "private"));
            sent?;
            assert_eq!(
                read.as_deref(),
                (status == "200 OK").then_some(b"{}".as_slice())
            );
        }
        Ok(())
    }

    #[test]
    fn desktop_preflight_arguments_use_the_real_channel_parser() -> Result<(), serde_json::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Args {
            intent: Intent,
            on_started: tauri::ipc::JavaScriptChannelId,
        }
        let args: Args = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../src/kernel-client/preflight.test.json"
        )))?;
        let Intent::Check { kind } = args.intent;
        assert_eq!(kind, super::super::NATIVE);
        let _ticket_channel = args.on_started;
        Ok(())
    }

    #[test]
    fn check_accepts_only_a_target_and_reports_indices_without_payloads(
    ) -> Result<(), serde_json::Error> {
        let check = json!({"action": "check", "kind": super::super::NATIVE.id()});
        assert!(serde_json::from_value::<Intent>(check.clone()).is_ok());
        for key in [
            "profile",
            "files",
            "source",
            "privateUrls",
            "build",
            "approvedNativeRevision",
        ] {
            let mut bad = check.clone();
            if let Some(map) = bad.as_object_mut() {
                map.insert(key.to_owned(), json!("private"));
            }
            assert!(serde_json::from_value::<Intent>(bad).is_err());
        }
        assert!(serde_json::from_value::<Intent>(
            json!({"action":"activate","kind":super::super::NATIVE.id()})
        )
        .is_err());
        let udp = Blocked::from(managed::Error::Prepare(providers::Issue::Source(
            TranslationIssue::GroupUdpPolicy(1),
        )));
        assert_eq!(serde_json::to_value(udp)?, json!({"group_udp_policy": 1}));
        let issue = TranslationIssue::AmbiguousMember(7);
        let blocked = Blocked::from(managed::Error::Prepare(providers::Issue::Prepare(
            PrepareIssue::Translate(issue),
        )));
        assert_eq!(
            serde_json::to_value(blocked)?,
            json!({"ambiguous_member":7})
        );
        Ok(())
    }

    #[test]
    fn download_and_binding_limits_have_the_same_redacted_response() -> Result<(), serde_json::Error>
    {
        let at = ProviderRef::Rule(7);
        for issue in [
            providers::Issue::ProviderSizeLimit(at),
            providers::Issue::Source(TranslationIssue::ProviderSizeLimit(at)),
            providers::Issue::Rule(RuleIssue::ProviderSizeLimit(at)),
            providers::Issue::Prepare(PrepareIssue::Rules(RuleIssue::ProviderSizeLimit(at))),
        ] {
            let blocked = Blocked::from(managed::Error::Prepare(issue));
            assert_eq!(
                serde_json::to_value(blocked)?,
                json!({"provider_size_limit":{"rule":7}})
            );
        }
        let host = Blocked::from(managed::Error::from(providers::Failure::BodyLimit));
        assert_eq!(serde_json::to_value(host)?, json!("host_size_limit"));
        Ok(())
    }

    #[test]
    fn check_snapshots_do_not_grant_permissions_or_allow_activation() -> Result<(), Issue> {
        let mut core = CoreData::new();
        assert!(Snapshot::capture(&core, Base::capture(&core)?).is_err());
        core.set_started_at(Some(std::time::Instant::now()));
        core.set_last_port(Some(12345));
        core.set_last_secret("private-token".to_owned());
        core.set_last_config_path(Some("local".to_owned()));
        core.set_confirmed_runtime_config(Some("rules: ['MATCH,DIRECT']".to_owned()));
        let base = Base::capture(&core)?;
        let current = Snapshot::capture(&core, base)?.request(PathBuf::from("home"))?;
        assert!(current.files.is_empty() && current.private_urls.is_empty());
        assert!(current.build.is_none() && current.input.approved_native_revision.is_none());
        assert_eq!(current.require(&current), Err(Issue::CheckOnly));
        core.set_confirmed_runtime_config(Some("rules: ['MATCH,REJECT']".to_owned()));
        assert_eq!(Snapshot::capture(&core, base).err(), Some(Issue::Stale));
        Ok(())
    }
}

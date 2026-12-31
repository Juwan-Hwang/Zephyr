//! A bounded memory cache of static comparisons. These results are not
//! preflight receipts and cannot be used to authorize a launch or a write.
mod analysis;
pub(crate) use analysis::Report;

use super::Previews;
use crate::{
    core_manager::core::{core_process::get_core_exe_path, crypto},
    kernel::{install::Installations, version_cache::Stamp},
    prism, KernelChannel, Settings,
};
use sha2::{Digest as _, Sha256};
use std::{collections::VecDeque, path::Path, sync::Mutex};
use tauri::{AppHandle, Manager as _};
use zephyr_kernel::{extension::pinned_plan, BuildFeatures, BuildIdentity, KernelKind, Platform};
use zephyr_kernel_install::read_provider_file;

type Revision = [u8; 32];

#[derive(Default)]
pub(crate) struct Cache {
    entries: Mutex<VecDeque<(String, Revision, Report)>>,
    pub(crate) worker: tokio::sync::Mutex<()>,
}

impl Cache {
    pub(crate) fn empty(&self) -> bool {
        self.entries
            .lock()
            .map_or(true, |entries| entries.is_empty())
    }

    fn lookup(&self, name: &str) -> Option<(Revision, Report)> {
        let entries = self.entries.lock().ok()?;
        entries
            .iter()
            .find(|entry| entry.0 == name)
            .map(|entry| (entry.1, entry.2))
    }

    fn save(&self, name: &str, revision: Revision, report: Report) {
        if let Ok(mut entries) = self.entries.lock() {
            entries.retain(|entry| entry.0 != name);
            if entries.len() >= 256 {
                entries.pop_front();
            }
            entries.push_back((name.to_owned(), revision, report));
        }
    }
}

#[derive(serde::Serialize)]
struct Target {
    kind: KernelKind,
    build: Option<BuildFeatures>,
    download: u64,
}

impl Target {
    fn pinned(kind: KernelKind, observed: Option<&BuildFeatures>, installed: bool) -> Self {
        let mut target = Self {
            kind,
            build: None,
            download: 0,
        };
        let Ok(plan) = pinned_plan(kind) else {
            return target;
        };
        let Some(file) = plan.files.get(plan.install_name) else {
            return target;
        };
        let Some(identity) = BuildIdentity::new(
            kind,
            plan.version,
            Platform::current(),
            file.as_str(),
            plan.expected_sha256.as_str(),
        ) else {
            return target;
        };
        let advertised = observed
            .filter(|features| features.identity == identity)
            .and_then(|features| features.advertised.clone());
        target.build = Some(BuildFeatures {
            identity,
            advertised,
        });
        if !installed {
            target.download = plan.size;
        }
        target
    }
}

pub(crate) struct Snapshot {
    targets: [Target; 3],
    revision: Revision,
    overlays: prism::overrides::OverrideMeta,
}

impl Snapshot {
    pub(crate) fn capture(app: &AppHandle, settings: &Settings) -> Option<Self> {
        // The offline analyzer cannot evaluate arbitrary scripts, injected DNS
        // or an unpinned channel. Do not reuse a result for a reduced policy.
        if settings.dns_rewrite_enabled == Some(true)
            || !settings.custom_args.is_empty()
            || settings.kernel_args.values().any(|args| !args.is_empty())
            || settings
                .kernel_channel
                .values()
                .any(|channel| *channel != KernelChannel::Pinned)
        {
            return None;
        }
        let generation = prism::host::current_prism_input_generation();
        let prism = app.try_state::<prism::PrismState>()?;
        let overlays = prism::overrides::load_meta(&prism).ok()?;
        let dir = prism::prism_data_dir(app).ok()?;
        for entry in std::fs::read_dir(dir).ok()? {
            if entry
                .ok()?
                .file_name()
                .to_string_lossy()
                .ends_with(".prism.yaml")
            {
                return None;
            }
        }
        let store = app.try_state::<Installations>()?;
        let prior = app.try_state::<Previews>()?.dependencies.probe_evidence();
        let targets = KernelKind::ALL.map(|kind| {
            let installed = store.known_installed(kind);
            let features = store.cached_features(kind);
            let observed = features.as_ref().or_else(|| {
                prior
                    .as_ref()
                    .map(zephyr_kernel_install::ProbeEvidence::features)
            });
            Target::pinned(kind, observed, installed)
        });
        let bundled = get_core_exe_path(app)
            .ok()
            .and_then(|path| Stamp::read(&path));
        let bytes = serde_json::to_vec(&(&targets, bundled, generation, settings.kernel)).ok()?;
        Some(Self {
            targets,
            overlays,
            revision: Sha256::digest(bytes).into(),
        })
    }

    pub(crate) fn report(
        &self,
        cache: &Cache,
        home: &Path,
        name: &str,
        family: Option<KernelKind>,
        settings: &Settings,
        analyze: bool,
    ) -> Option<Report> {
        let prior = cache.lookup(name);
        if (!analyze && prior.is_none())
            || self.overlays.items.iter().any(|item| {
                item.pending_removal
                    || (item.enabled
                        && (item.global || item.profile_ids.iter().any(|id| id == name)))
            })
        {
            return None;
        }
        let effective = settings.kernel.for_profile(family);
        if effective.flavor != zephyr_kernel::Flavor::Release {
            return None;
        }
        let remembered = settings.last_proxy_selection.get(name).map(String::as_str);
        let policy =
            super::supports_unprivileged_policy(settings).then(|| settings.to_global_prefs());
        let input = serde_json::to_vec(&(
            self.revision,
            family,
            effective,
            &policy,
            settings.tun_enabled,
            settings.protect_during_disconnect,
            settings.node_federation,
            remembered,
            settings.primary_group_preference.get(name),
        ))
        .ok()?;
        let bytes = read_provider_file(home, name, 10 * 1024 * 1024, &|| true).ok()?;
        let revision: Revision = Sha256::new()
            .chain_update(input)
            .chain_update(&bytes)
            .finalize()
            .into();
        if let Some((key, report)) = prior {
            if key == revision {
                return Some(report);
            }
        }
        if !analyze {
            return None;
        }
        let source = crypto::decode_profile(String::from_utf8(bytes).ok()?).ok()?;
        let report = analysis::analyze(
            &source,
            effective.kind,
            remembered,
            &self.targets,
            policy.as_ref(),
        );
        cache.save(name, revision, report);
        Some(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_kernel_catalog_rechecks_source_choice_build_and_dependency_context() {
        let dir = tempfile::tempdir().unwrap();
        let name = "local.yaml";
        let path = dir.path().join(name);
        std::fs::write(&path, "rules: ['MATCH,DIRECT']").unwrap();
        let cache = Cache::default();
        let settings = Settings::default();
        let mut snapshot = Snapshot {
            targets: KernelKind::ALL.map(|kind| Target::pinned(kind, None, false)),
            revision: [0; 32],
            overlays: prism::overrides::OverrideMeta::default(),
        };
        let read = |snapshot: &Snapshot, settings: &Settings, analyze| {
            snapshot.report(&cache, dir.path(), name, None, settings, analyze)
        };
        assert!(read(&snapshot, &settings, false).is_none());
        assert!(cache.empty());
        assert!(read(&snapshot, &settings, true).is_some());
        assert!(read(&snapshot, &settings, false).is_some());
        let mut changed = settings.clone();
        changed
            .last_proxy_selection
            .insert(name.to_owned(), r#"{"node":"private"}"#.to_owned());
        assert!(read(&snapshot, &changed, false).is_none());
        assert!(snapshot
            .report(
                &cache,
                dir.path(),
                name,
                Some(KernelKind::Mihomo),
                &settings,
                false
            )
            .is_none());
        snapshot.revision = [1; 32];
        assert!(read(&snapshot, &settings, false).is_none());
        snapshot.revision = [0; 32];
        std::fs::write(&path, "rules: ['MATCH,REJECT']").unwrap();
        assert!(read(&snapshot, &settings, false).is_none());
        std::fs::write(
            &path,
            "proxy-providers: {private: {url: 'https://secret.invalid'}}",
        )
        .unwrap();
        let view = serde_json::to_string(&read(&snapshot, &settings, true).unwrap()).unwrap();
        assert!(view.contains("dependency"));
        assert!(!view.contains("private") && !view.contains("secret"));
    }

    #[test]
    fn profile_kernel_catalog_recomputes_effective_policy_before_ranking() {
        let dir = tempfile::tempdir().unwrap();
        let name = "local.yaml";
        let original = "mode: rule\nmixed-port: 7988\nrules: ['MATCH,DIRECT']";
        std::fs::write(dir.path().join(name), original).unwrap();
        let cache = Cache::default();
        let snapshot = Snapshot {
            targets: KernelKind::ALL.map(|kind| Target::pinned(kind, None, false)),
            revision: [0; 32],
            overlays: prism::overrides::OverrideMeta::default(),
        };
        let read = |settings: &Settings| {
            assert!(snapshot
                .report(&cache, dir.path(), name, None, settings, false)
                .is_none());
            let report = snapshot
                .report(&cache, dir.path(), name, None, settings, true)
                .unwrap();
            assert!(snapshot
                .report(&cache, dir.path(), name, None, settings, false)
                .is_some());
            serde_json::to_value(report).unwrap()
        };
        let mut settings = Settings::default();
        let baseline = read(&settings);
        assert_eq!(baseline["candidates"][0]["status"], "static");
        settings.mode = Some("global".to_owned());
        let global = read(&settings);
        assert_eq!(global["candidates"][0]["status"], "blocked");
        assert_eq!(global["candidates"][0]["detail"], "selection");
        settings.mode = None;
        for (tun, protect) in [(true, false), (false, true)] {
            settings.tun_enabled = Some(tun);
            settings.protect_during_disconnect = Some(protect);
            let guarded = read(&settings);
            assert!(guarded["recommendation"].is_null());
            assert!(guarded["candidates"]
                .as_array()
                .unwrap()
                .iter()
                .all(|item| item["status"] == "unknown" && item["detail"] == "policy"));
        }
        settings.protect_during_disconnect = Some(false);
        assert_eq!(read(&settings)["candidates"], baseline["candidates"]);
        assert_eq!(
            std::fs::read_to_string(dir.path().join(name)).unwrap(),
            original
        );
    }

    #[test]
    fn profile_kernel_catalog_rejects_another_archives_features() {
        let kind = KernelKind::SingBox;
        let Some(mut observed) = Target::pinned(kind, None, true).build else {
            return;
        };
        observed.advertised = Some(vec![zephyr_kernel::Feature::ClashApi]);
        assert_eq!(
            Target::pinned(kind, Some(&observed), true).build.as_ref(),
            Some(&observed)
        );
        observed.identity.archive_sha256 = "0".repeat(64);
        let target = Target::pinned(kind, Some(&observed), false);
        assert!(target.download > 0);
        assert_eq!(target.build.unwrap().advertised, None);
    }
}

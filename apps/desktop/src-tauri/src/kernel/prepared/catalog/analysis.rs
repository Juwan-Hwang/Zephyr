//! Offline projections only. No download, probe, launch or preference write.
use super::Target;
use crate::core_manager::core::core_process::{project_runtime_policy, GlobalPreferences};
use serde::Serialize;
use serde_yaml::Value;
use zephyr_kernel::{
    canonical::Projection, managed, mihomo::profile_selectors, render::DiagKind, xray::render,
    BuildFeatures, Canonical, ImpactCode, KernelKind, Mihomo, RenderReport,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Issue {
    Build,
    Dependency,
    Selection,
    Source,
    Policy,
    Translation,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
struct Cost {
    selections: usize,
    losses: usize,
    helpers: usize,
    download: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", content = "detail", rename_all = "snake_case")]
enum Verdict {
    Unknown(Issue),
    Blocked(Issue),
    Static(Cost),
}

impl Verdict {
    fn from_report(report: &RenderReport) -> Self {
        if report.impacts.iter().any(|impact| impact.blocked) {
            return Self::Blocked(Issue::Policy);
        }
        let selections = report
            .impacts
            .iter()
            .filter(|impact| impact.code == ImpactCode::SelectionLost)
            .count();
        let approximations = report
            .diagnostics
            .iter()
            .filter(|item| matches!(item.kind, DiagKind::Approximated | DiagKind::FieldDropped))
            .count();
        Self::Static(Cost {
            selections,
            losses: report.impacts.len() - selections + approximations,
            ..Cost::default()
        })
    }
}

#[derive(Clone, Copy, Serialize)]
struct Candidate {
    kind: KernelKind,
    #[serde(flatten)]
    verdict: Verdict,
}

#[derive(Clone, Copy, Serialize)]
pub(crate) struct Report {
    sampled: u64,
    candidates: [Candidate; 3],
    recommendation: Option<KernelKind>,
}

fn recommend(current: KernelKind, candidates: &[Candidate]) -> Option<KernelKind> {
    if candidates
        .iter()
        .any(|item| item.kind == current && matches!(item.verdict, Verdict::Unknown(_)))
    {
        return None;
    }
    let mut ranked: Vec<_> =
        candidates
            .iter()
            .filter_map(|candidate| {
                let Verdict::Static(cost) = candidate.verdict else {
                    return None;
                };
                let kind = candidate.kind;
                (kind == current || crate::kernel::commands::independent_preference(kind))
                    .then_some((cost, kind != current, kind))
            })
            .collect();
    ranked.sort_unstable();
    let &(cost, changed, best) = ranked.first()?;
    if changed && ranked.get(1).is_some_and(|other| cost == other.0) {
        return None;
    }
    Some(best)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Remembered {
    group: Option<String>,
    node: String,
}

type Selection<'a> = Option<(Option<&'a str>, &'a str)>;

fn bundled(doc: &Value, saved: Selection<'_>) -> Verdict {
    let Some(pins) = profile_selectors(doc, false, saved) else {
        return Verdict::Blocked(Issue::Selection);
    };
    let choices: Vec<_> = pins
        .iter()
        .map(|(name, node)| (name.as_str(), node.as_str()))
        .collect();
    match Mihomo::default().project(Canonical::Parsed(doc), Some(&choices)) {
        Projection::Identity => Verdict::Static(Cost::default()),
        Projection::Derived { report, .. } => Verdict::from_report(&report),
        Projection::Blocked { report } => {
            let selection = report
                .impacts
                .iter()
                .any(|impact| impact.code == ImpactCode::SelectionLost);
            Verdict::Blocked(if selection {
                Issue::Selection
            } else {
                Issue::Policy
            })
        }
    }
}

fn sing_box(
    text: &str,
    build: &BuildFeatures,
    saved: Selection<'_>,
    secret: &str,
    controller_port: u16,
) -> Verdict {
    if build.advertised.is_none() {
        return Verdict::Unknown(Issue::Build);
    }
    let host = managed::Host {
        controller_port,
        secret,
        profile_id: "static",
    };
    let pending = match managed::prepare(
        text,
        build,
        managed::Providers::default(),
        managed::NativeTrust::Unconfirmed,
        &host,
        None,
        [0; 32],
    ) {
        Ok(pending) => pending,
        Err(managed::PrepareIssue::Translate(managed::TranslationIssue::Provider)) => {
            return Verdict::Unknown(Issue::Dependency)
        }
        Err(managed::PrepareIssue::Translate(managed::TranslationIssue::Native(_))) => {
            return Verdict::Unknown(Issue::Source)
        }
        Err(_) => return Verdict::Blocked(Issue::Translation),
    };
    if !pending.requests().is_empty() {
        return Verdict::Unknown(Issue::Dependency);
    }
    let Ok(bound) = pending.bind(std::collections::BTreeMap::new()) else {
        return Verdict::Unknown(Issue::Dependency);
    };
    match bound.finish_profile(saved) {
        Ok((audit, _)) => Verdict::from_report(audit.report()),
        Err(managed::AuditIssue::Path(managed::PathIssue::Selection(..))) => {
            Verdict::Blocked(Issue::Selection)
        }
        Err(_) => Verdict::Blocked(Issue::Policy),
    }
}

fn xray(text: &str, build: &BuildFeatures, saved: Selection<'_>) -> Verdict {
    let Some((source, port, pins)) = render::profile_input(text, None, saved) else {
        return Verdict::Blocked(if saved.is_some() {
            Issue::Selection
        } else {
            Issue::Source
        });
    };
    match render::prepare(&source, build, port, None, &pins) {
        Ok(_) => Verdict::Static(Cost::default()),
        Err(render::Failure::Build | render::Failure::Host) => Verdict::Unknown(Issue::Build),
        Err(render::Failure::Policy(_)) => Verdict::Blocked(Issue::Policy),
        Err(_) => Verdict::Blocked(Issue::Translation),
    }
}

struct Input<'a> {
    doc: Value,
    text: String,
    secret: String,
    controller_port: u16,
    saved: Selection<'a>,
}

impl<'a> Input<'a> {
    fn parse(
        source: &str,
        saved: Selection<'a>,
        policy: Option<&GlobalPreferences>,
    ) -> Result<Self, Issue> {
        let prefs = policy.ok_or(Issue::Policy)?;
        let secret = uuid::Uuid::new_v4().simple().to_string();
        let (mut doc, controller_port) =
            project_runtime_policy(source, &secret, Some(prefs), None).ok_or(Issue::Source)?;
        doc.apply_merge().map_err(|_merge| Issue::Source)?;
        let root = doc.as_mapping().ok_or(Issue::Source)?;
        if root
            .get("tun")
            .and_then(|tun| tun.get("enable"))
            .is_some_and(|enabled| enabled.as_bool() != Some(false))
            || root
                .get("allow-lan")
                .is_some_and(|value| value.as_bool() != Some(false))
            || controller_port == 0
        {
            return Err(Issue::Policy);
        }
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        if prefs.node_federation && crate::kernel::supervisor::federation::needs_helper(&doc) {
            return Err(Issue::Dependency);
        }
        // Unbound external content must never produce a positive cache hit.
        if ["proxy-providers", "rule-providers", "sub-rules", "geox-url"]
            .iter()
            .any(|key| root.contains_key(*key))
        {
            return Err(Issue::Dependency);
        }
        if !["rules", "proxies", "proxy-groups"]
            .iter()
            .any(|key| root.get(*key).is_some_and(Value::is_sequence))
        {
            return Err(Issue::Source);
        }
        let text = serde_yaml::to_string(&doc).map_err(|_yaml| Issue::Source)?;
        Ok(Self {
            doc,
            text,
            secret,
            controller_port,
            saved,
        })
    }

    fn evaluate(&self, target: &Target) -> Verdict {
        let mut result = match (target.kind, &target.build) {
            (KernelKind::Mihomo, _) => bundled(&self.doc, self.saved),
            (KernelKind::SingBox, Some(build)) => sing_box(
                &self.text,
                build,
                self.saved,
                &self.secret,
                self.controller_port,
            ),
            (KernelKind::Xray, Some(build)) => xray(&self.text, build, self.saved),
            (_, None) => Verdict::Unknown(Issue::Build),
        };
        if let Verdict::Static(cost) = &mut result {
            cost.download = target.download;
        }
        result
    }
}

pub(super) fn analyze(
    source: &str,
    current: KernelKind,
    remembered: Option<&str>,
    targets: &[Target; 3],
    policy: Option<&GlobalPreferences>,
) -> Report {
    let memory = remembered
        .map(serde_json::from_str::<Remembered>)
        .transpose();
    let input = match &memory {
        Ok(saved) => Input::parse(
            source,
            saved
                .as_ref()
                .map(|item| (item.group.as_deref(), item.node.as_str())),
            policy,
        ),
        Err(_) => Err(Issue::Selection),
    };
    let candidates = targets.each_ref().map(|target| Candidate {
        kind: target.kind,
        verdict: match &input {
            Ok(parsed) => parsed.evaluate(target),
            Err(issue) => Verdict::Unknown(*issue),
        },
    });
    Report {
        sampled: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
        recommendation: recommend(current, &candidates),
        candidates,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use KernelKind::{Mihomo as Bundled, SingBox};

    #[test]
    fn profile_kernel_catalog_projects_ports_and_policy_without_a_diagnostic_listener() {
        let source = "external-controller: 127.0.0.1:9931\ntun: {enable: true}\nallow-lan: true\nipv6: true\nmixed-port: 7999\nrules: ['MATCH,DIRECT']";
        let prefs = GlobalPreferences {
            tun_enabled: Some(false),
            allow_lan: Some(false),
            mixed_port: Some(0),
            socks_port: Some(11080),
            ipv6: Some(false),
            ..GlobalPreferences::default()
        };
        let input = Input::parse(source, None, Some(&prefs)).unwrap();
        assert_eq!(input.controller_port, 9931);
        assert_eq!(input.doc["mixed-port"], 0);
        assert_eq!(input.doc["socks-port"], 11080);
        assert_eq!(input.doc["ipv6"], false);
        assert_eq!(input.doc["tun"]["enable"], false);
        assert!(input.doc.get("listeners").is_none());
        assert!(matches!(
            Input::parse(source, None, Some(&GlobalPreferences::default())),
            Err(Issue::Policy)
        ));
    }

    #[test]
    fn profile_kernel_catalog_critical_block_never_wins_and_unknown_is_not_a_pass() {
        let current = Candidate {
            kind: SingBox,
            verdict: Verdict::Blocked(Issue::Policy),
        };
        let other = Candidate {
            kind: Bundled,
            verdict: Verdict::Static(Cost {
                losses: 10,
                ..Cost::default()
            }),
        };
        assert_eq!(recommend(SingBox, &[current, other]), Some(Bundled));
        let unknown = Candidate {
            kind: SingBox,
            verdict: Verdict::Unknown(Issue::Build),
        };
        assert_eq!(recommend(SingBox, &[unknown, other]), None);
        assert_eq!(recommend(Bundled, &[unknown, other]), Some(Bundled));
        assert_eq!(recommend(SingBox, &[current]), None);
    }

    #[test]
    fn profile_kernel_catalog_ties_keep_current_and_costs_are_lexicographic() {
        let first = Candidate {
            kind: Bundled,
            verdict: Verdict::Static(Cost::default()),
        };
        let second = Candidate {
            kind: SingBox,
            ..first
        };
        assert_eq!(recommend(SingBox, &[first, second]), Some(SingBox));
        let selection = Cost {
            selections: 1,
            ..Cost::default()
        };
        let losses = Cost {
            losses: 10,
            ..Cost::default()
        };
        let helper = Cost {
            helpers: 1,
            ..Cost::default()
        };
        let install = Cost {
            download: u64::MAX,
            ..Cost::default()
        };
        assert!(selection > losses && losses > helper && helper > install);
    }

    #[test]
    fn profile_kernel_catalog_rejects_loss_of_the_only_exit_without_exposing_names() {
        let targets = KernelKind::ALL.map(|kind| Target::pinned(kind, None, false));
        let report = analyze("proxies: [{name: private, type: naive}]\nproxy-groups: [{name: Work, type: select, proxies: [private]}]\nrules: ['MATCH,Work']", Bundled, None, &targets, Some(&GlobalPreferences::default()));
        assert!(matches!(report.candidates[0].verdict, Verdict::Blocked(_)));
        assert_eq!(report.candidates[1].verdict, Verdict::Unknown(Issue::Build));
        let view = serde_json::to_string(&report).unwrap();
        assert!(!view.contains("private") && !view.contains("Work"));
    }
}

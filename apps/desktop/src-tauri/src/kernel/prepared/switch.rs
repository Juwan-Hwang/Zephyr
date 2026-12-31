//! Only the backend can supply the accepted source, exact selection evidence
//! and permission to use previously checked offline dependencies.
use super::{
    admission::{self, HandoffError, HandoffResult},
    check, cold,
    handoff::ManagedPlan,
    managed::{Error, Intent},
    native::eligible,
    providers::Decision,
    AppHandle, Base, Delivery, Issue, PreparedChange, Previews, Uuid, NATIVE,
};
use std::{sync::Arc, time::Duration};
use tauri::Manager as _;
use tauri_plugin_dialog::{DialogExt as _, MessageDialogButtons};
use zephyr_kernel::selection::PreferenceEdit;

pub(super) enum Switch {
    Extension(Box<ManagedPlan>, cold::LaunchAccess),
    Bundled(Box<super::profile::BundledPlan>),
}

fn consent(
    target: zephyr_kernel::KernelKind,
    stale: &[Duration],
    version: &str,
    edit: Option<PreferenceEdit>,
    route_notice: Option<&str>,
    check: impl Fn() -> Result<(), Issue>,
    ask: impl Fn(String) -> bool,
) -> Result<bool, Issue> {
    check()?;
    if let Some(oldest) = stale.iter().max() {
        if !ask(format!(
            "Use {} previously checked, expired dependencies for this switch? The oldest was fetched {} seconds ago. These files may contain outdated rules or server addresses.",
            stale.len(), oldest.as_secs()
        )) {
            return Err(Issue::Cancelled);
        }
        check()?;
    }
    let name = target.id();
    let scope = match edit {
        None => "This switch leaves the default and profile settings unchanged.",
        Some(PreferenceEdit::Default { .. }) => "After verification, this becomes the default for every profile without an override.",
        Some(PreferenceEdit::Override { after: None, .. }) => "After verification, this profile will follow the global default again.",
        Some(PreferenceEdit::Override { after: Some(_), .. }) => "After verification, only this profile will use this kernel. The global default stays unchanged.",
    };
    let routing = route_notice.unwrap_or("No elevation, TUN or automatic system proxy changes.");
    if !ask(format!("Switch the active profile to managed {name} {version}?

This will stop the current process and interrupt its connections. Zephyr will keep an encrypted recovery copy and try to restore the previous process if startup fails. {scope}\n\n{routing}")) {
        return Err(Issue::Cancelled);
    }
    check()?;
    Ok(!stale.is_empty())
}

impl Switch {
    pub(super) fn prompt(app: &AppHandle, id: Uuid) -> Result<Self, Error> {
        Self::prepare(app, id, |message| {
            app.dialog()
                .message(message)
                .title("Zephyr")
                .buttons(MessageDialogButtons::OkCancel)
                .blocking_show()
        })
    }

    fn prepare(app: &AppHandle, id: Uuid, ask: impl Fn(String) -> bool) -> Result<Self, Error> {
        admission::desktop(app)?;
        let previews = app.state::<Previews>();
        let claim = previews
            .plans
            .claim(NATIVE, id.as_u128())
            .map_err(Issue::from)?;
        let change = claim.candidate();
        #[cfg(target_os = "linux")]
        if let Delivery::Reselect(plan) = &change.delivery {
            eligible(app)?;
            let base = change.base;
            change.require(Base::read(app)?, None)?;
            let dialog = Arc::clone(&previews.picker)
                .try_lock_owned()
                .map_err(|_busy| Issue::Busy)?;
            claim.check().map_err(Issue::from)?;
            if !ask(format!("Restart the current kernel with member {} of static group {}? This interrupts existing connections. Zephyr will keep the previous configuration for recovery. The subscription and kernel preferences stay unchanged.", plan.member.saturating_add(1), plan.group.saturating_add(1))) {
                return Err(Issue::Cancelled.into());
            }
            drop(dialog);
            base.require(Base::read(app)?)?;
            let admission = PreparedChange::verify_claim(app, claim, None, false)?;
            let plan = ManagedPlan::prepare(app, id, admission, None, false)?;
            let access = plan.access(app)?;
            return Ok(Self::Extension(Box::new(plan), access));
        }
        if let Delivery::Bundled {
            request, checked, ..
        } = &change.delivery
        {
            if request.intent != Intent::Activate || request.activation.is_some() {
                return Err(Issue::CheckOnly.into());
            }
            let current = Arc::clone(request);
            let base = change.base;
            super::profile::confirm(app, &current)?;
            let hosted = admission::request(app, &current)?;
            let routing = super::profile::route_notice(current.target, hosted, false);
            let dialog = Arc::clone(&previews.picker)
                .try_lock_owned()
                .map_err(|_busy| Issue::Busy)?;
            consent(
                current.target,
                &[],
                &checked.launch().identity().version.raw,
                current.preference.map(|c| c.edit),
                routing.as_deref(),
                || {
                    claim.check().map_err(Issue::from)?;
                    base.require(Base::read(app)?)
                },
                ask,
            )?;
            drop(dialog);
            let admission = PreparedChange::verify_claim(app, claim, Some(&current), false)?;
            return Ok(Self::Bundled(Box::new(
                super::profile::BundledPlan::prepare(app, id, admission)?,
            )));
        }
        let (request, stale, version) = match &change.delivery {
            Delivery::Managed {
                request,
                decision: Decision::CheckPassed(checked),
            } => (request, checked.stale_ages(), checked.version()),
            #[cfg(target_os = "linux")]
            Delivery::Routed { request, candidate } => (
                request,
                Vec::new(),
                candidate.receipt().identity().version.raw.as_str(),
            ),
            #[cfg(target_os = "linux")]
            Delivery::Reselect(_) => return Err(Issue::CheckOnly.into()),
            Delivery::Native { .. }
            | Delivery::Bundled { .. }
            | Delivery::Managed {
                decision: Decision::Retain(_),
                ..
            } => return Err(Issue::CheckOnly.into()),
        };
        let base = change.base;
        let active = || claim.check().is_ok();
        let (current, text) = match request.intent {
            Intent::Restart if stale.is_empty() => {
                eligible(app)?;
                let text = super::profile::version_text(app, base, request, &active)?;
                (Arc::clone(request), text)
            }
            Intent::Activate => {
                let (mut current, text) = check::switch_request(
                    app,
                    check::Target::Exact(request.target),
                    base,
                    &active,
                )?;
                current.preference = request.preference;
                cold::confirm_switch(app, &current)?;
                (Arc::new(current), text)
            }
            Intent::Reapply | Intent::Restart | Intent::Check => {
                return Err(Issue::CheckOnly.into())
            }
        };
        change.require(Base::read(app)?, Some(&current))?;
        let hosted = admission::request(app, &current)?;
        let routing =
            super::profile::route_notice(current.target, hosted, current.input.launch.elevated);
        let dialog = Arc::clone(&previews.picker)
            .try_lock_owned()
            .map_err(|_busy| Issue::Busy)?;
        let accepted_stale = consent(
            request.target,
            &stale,
            version,
            request.preference.map(|commit| commit.edit),
            routing.as_deref(),
            || {
                claim.check().map_err(Issue::from)?;
                base.require(Base::read(app)?)
            },
            ask,
        )?;
        drop(dialog);
        #[cfg(target_os = "macos")]
        if current.input.launch.elevated {
            claim.check().map_err(Issue::from)?;
            base.require(Base::read(app)?)?;
            admission::authorize_host()?;
        }
        let admission = PreparedChange::verify_claim(app, claim, Some(&current), accepted_stale)?;
        let plan = ManagedPlan::prepare(app, id, admission, Some(text), accepted_stale)?;
        let access = plan.access(app)?;
        Ok(Self::Extension(Box::new(plan), access))
    }

    pub(super) fn run(self, app: &AppHandle) -> Result<HandoffResult, HandoffError> {
        match self {
            Self::Extension(plan, access) => plan.run(app, access),
            Self::Bundled(plan) => plan.run(app),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn consent_is_scoped_to_the_live_plan_and_each_disclosed_risk() {
        let stale = [Duration::from_secs(123), Duration::from_secs(456)];
        for (expire_at, decline_at, expected, dialogs) in [
            (0, 3, Err(Issue::Expired), 0),
            (1, 3, Err(Issue::Expired), 1),
            (2, 3, Err(Issue::Expired), 2),
            (3, 1, Err(Issue::Cancelled), 1),
            (3, 2, Err(Issue::Cancelled), 2),
            (3, 3, Ok(true), 2),
        ] {
            let shown = Cell::new(0);
            let result = consent(
                NATIVE,
                &stale,
                "1.0",
                None,
                None,
                || {
                    if shown.get() == expire_at {
                        Err(Issue::Expired)
                    } else {
                        Ok(())
                    }
                },
                |message| {
                    if shown.get() == 0 {
                        assert!(message.contains("456 seconds"));
                    } else {
                        assert!(message.contains("interrupt its connections"));
                    }
                    shown.set(shown.get() + 1);
                    shown.get() != decline_at
                },
            );
            assert_eq!((result, shown.get()), (expected, dialogs));
        }
        assert_eq!(
            consent(
                NATIVE,
                &[],
                "1.0",
                None,
                None,
                || Ok(()),
                |message| message.contains("recovery")
            ),
            Ok(false)
        );
    }

    #[test]
    fn managed_tun_switch_discloses_routing_before_acceptance() {
        for (target, elevated, warning) in [
            (NATIVE, true, "local proxy ports"),
            (
                zephyr_kernel::KernelKind::Mihomo,
                false,
                "directly to the network",
            ),
        ] {
            let routing = super::super::profile::route_notice(target, !elevated, elevated);
            let result = consent(
                target,
                &[],
                "1.0",
                None,
                routing.as_deref(),
                || Ok(()),
                |message| {
                    assert!(message.contains("IPv4, IPv6 and DNS"));
                    assert!(message.contains(super::super::profile::HOST_NAME));
                    assert!(message.contains(warning));
                    assert!(!message.contains("No elevation"));
                    false
                },
            );
            assert_eq!(result, Err(Issue::Cancelled));
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod live;

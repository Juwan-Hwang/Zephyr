//! Only the backend can supply the accepted source, exact selection evidence
//! and permission to use previously checked offline dependencies.
use super::{
    admission::{HandoffError, HandoffResult},
    check, cold,
    handoff::ManagedPlan,
    install,
    managed::{Error, Intent},
    native::eligible,
    providers::Decision,
    AppHandle, Base, CoreState, Delivery, Issue, PreparedChange, Previews, Uuid, NATIVE,
};
use crate::kernel::state::AcceptedText;
use std::{sync::Arc, time::Duration};
use tauri::Manager as _;
use tauri_plugin_dialog::{DialogExt as _, MessageDialogButtons};
use zephyr_kernel::selection::PreferenceEdit;

pub(super) struct Switch {
    plan: ManagedPlan,
    text: Arc<AcceptedText>,
    access: cold::LaunchAccess,
}

fn consent(
    target: zephyr_kernel::KernelKind,
    stale: &[Duration],
    version: &str,
    edit: Option<PreferenceEdit>,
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
    if !ask(format!("Switch the active profile to managed {name} {version}?

This will stop the current process and interrupt its connections. Zephyr will keep an encrypted recovery copy and try to restore the previous process if startup fails. {scope} No elevation, TUN or automatic system proxy changes.")) {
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
        install::developer_access().map_err(|_disabled| Issue::Unavailable)?;
        eligible(app)?;
        let previews = app.state::<Previews>();
        let claim = previews
            .plans
            .claim(NATIVE, id.as_u128())
            .map_err(Issue::from)?;
        let change = claim.candidate();
        let (request, stale, version) = match &change.delivery {
            Delivery::Managed {
                request,
                decision: Decision::CheckPassed(checked),
            } => (request, checked.stale_ages(), checked.version()),
            Delivery::Routed { request, candidate } => (
                request,
                Vec::new(),
                candidate.receipt().identity().version.raw.as_str(),
            ),
            _ => return Err(Issue::CheckOnly.into()),
        };
        if request.intent != Intent::Activate {
            return Err(Issue::CheckOnly.into());
        }
        let base = change.base;
        let (mut current, text) =
            check::switch_request(app, request.target, base, &|| claim.check().is_ok())?;
        current.preference = request.preference;
        cold::confirm_switch(app, &current)?;
        change.require(Base::read(app)?, Some(&current))?;
        let source = text.profile.as_ref().ok_or(Issue::RebuildProfile)?;
        let dialog = Arc::clone(&previews.picker)
            .try_lock_owned()
            .map_err(|_busy| Issue::Busy)?;
        let accepted_stale = consent(
            request.target,
            &stale,
            version,
            request.preference.map(|commit| commit.edit),
            || {
                claim.check().map_err(Issue::from)?;
                base.require(Base::read(app)?)
            },
            ask,
        )?;
        drop(dialog);
        let admission = PreparedChange::verify_claim(app, claim, Some(&current), accepted_stale)?;
        let plan = ManagedPlan::prepare(
            app,
            id,
            admission,
            source.original.as_bytes(),
            accepted_stale,
        )?;
        let access = plan.access(app)?;
        Ok(Self { plan, text, access })
    }

    pub(super) fn run(self, app: &AppHandle) -> Result<HandoffResult, HandoffError> {
        let Self { plan, text, access } = self;
        plan.run(
            app,
            |base, request| {
                cold::confirm_switch(app, request)?;
                let slot = app.state::<CoreState>();
                let core = slot.0.lock().map_err(|_lock| Issue::Unavailable)?;
                base.require(Base::capture(&core)?)?;
                if !core
                    .profile_input()
                    .is_some_and(|live| Arc::ptr_eq(&live, &text))
                {
                    return Err(Issue::Stale);
                }
                drop(core);
                Ok(())
            },
            access,
        )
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
                || Ok(()),
                |message| message.contains("recovery")
            ),
            Ok(false)
        );
    }
}

#[cfg(test)]
mod live;

//! Establish the user's outgoing route before switching the live mode.
use super::{DispatchError, Writer};
use std::time::Duration;
use zephyr_kernel::{control::GlobalRoute, mihomo::Choices, ClashRequest};

const UNAVAILABLE: &str = "Cannot verify the proxy route. Select a proxy and try again";
const UNCONFIRMED: &str = "Proxy selection is unconfirmed. Mode change cancelled";

/// A rule selector and its value before the user asked to carry the current
/// GLOBAL target. A concurrent selection takes precedence.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RuleCarry {
    pub group: String,
    pub previous: String,
    pub target: String,
}

#[derive(Clone, Copy)]
pub(crate) enum ModeRoute<'a> {
    Global(Option<&'a str>),
    Rule(&'a RuleCarry),
}

impl ModeRoute<'_> {
    fn check(self, choices: &Choices) -> Option<GlobalRoute> {
        match self {
            Self::Global(target) => choices.selector_route("GLOBAL", target),
            Self::Rule(carry) => {
                let group = carry.group.as_str();
                let target = carry.target.as_str();
                // Verify both ends on the same samples before and after PUT.
                if matches!(group, "GLOBAL" | "" | "." | "..")
                    || ClashRequest::try_select(group, target).is_none()
                    || group.chars().any(char::is_control)
                    || choices.selector_route("GLOBAL", Some(target))? != GlobalRoute::Confirmed
                {
                    return None;
                }
                let selected = choices.selected(group)?;
                if selected != carry.previous && selected != target {
                    return None;
                }
                // GLOBAL may refer to the very selector we are returning to.
                if group == target {
                    return choices.selector_route(group, None);
                }
                choices.selector_route(group, Some(target))
            }
        }
    }

    fn request(self) -> Option<ClashRequest> {
        match self {
            Self::Global(target) => ClashRequest::try_select("GLOBAL", target?),
            Self::Rule(carry) => ClashRequest::try_select(&carry.group, &carry.target),
        }
    }
}

impl Writer<'_> {
    fn routing_sample(&self, request: &ClashRequest) -> Option<Vec<u8>> {
        let (status, bytes) = self.send(request, Duration::from_secs(1)).ok()?;
        status.is_success().then_some(bytes)
    }

    /// The caller holds the start, mode and config guards through the PATCH.
    /// A successful PUT alone cannot authorize a mode change.
    pub(crate) fn prepare_selection(
        &self,
        delivered: &str,
        selection: ModeRoute<'_>,
        changed: impl FnOnce(),
    ) -> Result<(), &'static str> {
        let read = || {
            self.current().then_some(())?;
            let proxies = self.routing_sample(&ClashRequest::proxies())?;
            self.current().then_some(())?;
            let providers = self.routing_sample(&ClashRequest::proxy_providers())?;
            selection.check(&Choices::read(delivered, &proxies, &providers)?)
        };
        let route = read().ok_or(UNAVAILABLE)?;
        if !self.current() {
            return Err(UNAVAILABLE);
        }
        if route == GlobalRoute::Confirmed {
            // Also fence off a pending subscription restore when the user
            // explicitly adopts its temporary choice without sending a PUT.
            changed();
            return Ok(());
        }
        let request = selection.request().ok_or(UNAVAILABLE)?;
        match self.send(&request, Duration::from_secs(1)) {
            Ok((status, _body)) if status.is_success() => changed(),
            Err(DispatchError::Unconfirmed) => {
                changed();
                return Err(UNCONFIRMED);
            }
            _ => return Err(UNAVAILABLE),
        }
        if read() != Some(GlobalRoute::Confirmed) || !self.current() {
            return Err(UNCONFIRMED);
        }
        Ok(())
    }
}

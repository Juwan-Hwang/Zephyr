//! Establish the user's outgoing route before switching the live mode.
use super::ClashApi;
use reqwest::blocking::Client;
use std::io::Read as _;
use zephyr_kernel::{control::GlobalRoute, mihomo::Choices, ClashRequest};

const UNAVAILABLE: &str = "Cannot verify the GLOBAL proxy route. Select a proxy and try again";
const UNCONFIRMED: &str = "GLOBAL selection is unconfirmed. Mode change cancelled";

impl ClashApi<'_> {
    fn routing_sample(self, client: &Client, request: &ClashRequest) -> Option<Vec<u8>> {
        const LIMIT: u64 = 16 * 1024 * 1024;
        let response = self.request_blocking(client, request).send().ok()?;
        if !response.status().is_success() || response.content_length().is_some_and(|n| n > LIMIT) {
            return None;
        }
        // Preserve duplicate keys until the dialect can reject them.
        let mut bytes = Vec::new();
        if response.take(LIMIT + 1).read_to_end(&mut bytes).ok()? > usize::try_from(LIMIT).ok()? {
            return None;
        }
        Some(bytes)
    }

    /// The caller holds the start, mode and config guards through the PATCH.
    /// A successful PUT alone cannot authorize a mode change.
    pub(crate) fn prepare_global(
        self,
        client: &Client,
        delivered: &str,
        target: Option<&str>,
        current: &dyn Fn() -> bool,
        changed: impl FnOnce(),
    ) -> Result<(), &'static str> {
        let read = || {
            current().then_some(())?;
            let proxies = self.routing_sample(client, &ClashRequest::proxies())?;
            current().then_some(())?;
            let providers = self.routing_sample(client, &ClashRequest::proxy_providers())?;
            Choices::read(delivered, &proxies, &providers)?.selector_route("GLOBAL", target)
        };
        let route = read().ok_or(UNAVAILABLE)?;
        if !current() {
            return Err(UNAVAILABLE);
        }
        if route == GlobalRoute::Confirmed {
            // Also fence off a pending subscription restore when the user
            // explicitly adopts its temporary choice without sending a PUT.
            changed();
            return Ok(());
        }
        let request = ClashRequest::select("GLOBAL", target.ok_or(UNAVAILABLE)?);
        match self.request_blocking(client, &request).send() {
            Ok(response) if response.status().is_success() => changed(),
            Err(error) if !error.is_connect() && !error.is_builder() => {
                changed();
                return Err(UNCONFIRMED);
            }
            _ => return Err(UNAVAILABLE),
        }
        if read() != Some(GlobalRoute::Confirmed) || !current() {
            return Err(UNCONFIRMED);
        }
        Ok(())
    }
}

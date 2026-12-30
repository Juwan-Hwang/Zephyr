//! Accumulate one complete sample. A wildcard, shared tuple or another
//! process on the same endpoint cannot authorize a disruptive handoff.
use std::{collections::BTreeSet, net::SocketAddr};
use zephyr_kernel::NativeTransport;

pub(super) type Bindings = BTreeSet<(SocketAddr, NativeTransport)>;

pub(super) struct Evidence<'a> {
    required: &'a Bindings,
    seen: Bindings,
}

impl<'a> Evidence<'a> {
    pub(super) const fn new(required: &'a Bindings) -> Self {
        Self {
            required,
            seen: Bindings::new(),
        }
    }

    pub(super) fn observe(
        &mut self,
        address: SocketAddr,
        transport: NativeTransport,
        owned: bool,
    ) -> Option<()> {
        if address.ip().is_unspecified()
            && self.required.iter().any(|(addr, protocol)| {
                *protocol == transport
                    && addr.port() == address.port()
                    && addr.is_ipv6() == address.is_ipv6()
            })
        {
            return None;
        }
        let key = (address, transport);
        if self.required.contains(&key) && (!owned || !self.seen.insert(key)) {
            return None;
        }
        Some(())
    }

    pub(super) fn complete(&self) -> bool {
        !self.required.is_empty() && &self.seen == self.required
    }
}

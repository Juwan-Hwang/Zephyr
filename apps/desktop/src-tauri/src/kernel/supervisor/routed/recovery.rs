//! A private RPC endpoint lives for exactly one process. Only static source
//! selections are replayed. A runtime override cannot grant a future write.
use super::{Audited, Candidate, Endpoint};
use crate::kernel::providers::recovery::Binding;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
};
use zephyr_kernel::{xray::render, KernelKind, NativeTransport};
use zephyr_kernel_install::{
    recovery::{ManagedImage, ManagedSource, SealedSnapshot},
    CheckedConfig, ProbedBuild,
};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Context {
    pub binding: Binding,
    mixed: u16,
    choices: BTreeMap<usize, usize>,
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

impl Candidate {
    pub(crate) const fn receipt(&self) -> &CheckedConfig {
        &self.checked
    }

    pub(crate) fn check_endpoint(&self) -> io::Result<()> {
        if !self.endpoint.vacant() {
            return Err(io::ErrorKind::AddrInUse.into());
        }
        Ok(())
    }

    pub(crate) fn receipt_mut(&mut self) -> io::Result<&mut CheckedConfig> {
        self.check_endpoint()?;
        Ok(&mut self.checked)
    }

    pub(crate) fn bindings(&self) -> BTreeSet<(SocketAddr, NativeTransport)> {
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, self.document.mixed()));
        BTreeSet::from([
            (address, NativeTransport::Tcp),
            (address, NativeTransport::Udp),
        ])
    }

    pub(crate) fn audit(&self) -> Arc<Audited> {
        Arc::clone(&self.document)
    }

    pub(crate) fn seal(
        &self,
        original: &[u8],
        binding: &Binding,
        key: &[u8; 32],
        id: [u8; 16],
    ) -> io::Result<SealedSnapshot> {
        // Keep the original subscription independent of the accepted runtime
        // input. The latter includes host rules and the active mode.
        if binding.device.is_some()
            || binding.build.as_ref() != self.checked.identity()
            || binding.build.kind != KernelKind::Xray
            || self.document.source_revision() != binding.scope
            || <[u8; 32]>::from(Sha256::digest(original)) != binding.source_revision
        {
            return Err(invalid());
        }
        let context = Context {
            binding: binding.clone(),
            mixed: self.document.mixed(),
            choices: self.document.choices(),
        };
        ManagedSource {
            original,
            effective: &self.effective,
            context: &serde_json::to_vec(&context)?,
            providers: &BTreeMap::new(),
        }
        .seal_routed(&self.checked, &self.document, &binding.profile, key, id)
    }

    pub(crate) fn replay(
        image: &ManagedImage,
        context: &Context,
        probed: ProbedBuild,
        active: &dyn Fn() -> bool,
    ) -> io::Result<Self> {
        if context.binding.build.kind != KernelKind::Xray || !active() {
            return Err(invalid());
        }
        let endpoint = Endpoint::reserve()?;
        let document = render::prepare(
            image.effective(),
            probed.evidence.features(),
            context.mixed,
            Some(endpoint.path()),
            &context.choices,
        )
        .map_err(|_issue| invalid())?;
        if document.choices() != context.choices
            || document.source_revision() != context.binding.scope
        {
            return Err(invalid());
        }
        let checked = image.recheck_routed(probed, &document, active)?;
        Ok(Self {
            effective: Arc::from(image.effective()),
            endpoint,
            document: Arc::new(document),
            checked,
        })
    }
}

//! Borrow a checked plan without granting it any activation authority.
use super::{providers, AppHandle, Base, CoreState, Delivery, Issue, Previews, Uuid, NATIVE};
use crate::{
    core_manager::{
        core::{core_process::get_core_exe_path, tun_manager},
        resolve_app_paths,
    },
    kernel::supervisor::{comparison::Comparison, ProcessOwner, ProcessRole},
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tauri::Manager as _;
use zephyr_kernel::{
    comparison::{Report, Scope},
    singbox::comparison::ProbePath,
    KernelKind,
};
use zephyr_kernel_install::recovery::BundledLaunch;

const TARGET: &str = "https://www.gstatic.com/generate_204";

pub(super) fn current_primary(app: &AppHandle, base: Base) -> bool {
    let Some(run) = base.run else {
        return false;
    };
    app.state::<CoreState>().0.lock().is_ok_and(|core| {
        Base::capture(&core).ok() == Some(base)
            && core.kernel() == KernelKind::Mihomo
            && core
                .process()
                .is_some_and(|child| child.bundled_current(run))
    })
}

pub(super) async fn probe(app: AppHandle, id: Uuid, node: usize) -> Result<Report, Issue> {
    let inspection = Arc::new(
        app.state::<Previews>()
            .plans
            .inspect(NATIVE, id.as_u128())?,
    );
    let change = inspection.candidate()?;
    let base = change.base;
    let run = base.run.ok_or(Issue::Unconfirmed)?;
    let Delivery::Managed {
        request,
        decision: providers::Decision::CheckPassed(candidate),
    } = &change.delivery
    else {
        return Err(Issue::Unavailable);
    };
    if request.target != NATIVE {
        return Err(Issue::Unavailable);
    }
    let audit = candidate.audited();
    if !matches!(audit.paths().proxies.get(node), Some(Some(_)))
        || audit.paths().providers.contains_key(&node)
    {
        return Err(Issue::Selection);
    }
    let revision = audit.source_revision();
    let features = audit.build().clone();
    let receipt = candidate
        .checked(false)
        .map_err(|_check| Issue::Unconfirmed)?
        .receipt();
    let source = Arc::clone(&request.input.source);
    let until = Instant::now() + Duration::from_secs(90);
    let epoch = tun_manager::live_tun_state_epoch();
    let tun = tun_manager::is_tun_mode();
    let handle = app.clone();
    let active = Arc::new(move || {
        Instant::now() < until
            && inspection.candidate().is_ok()
            && epoch == tun_manager::live_tun_state_epoch()
            && !tun_manager::is_tun_toggling()
            && tun == tun_manager::is_tun_mode()
            && current_primary(&handle, base)
    });
    let work = Arc::clone(&active);
    let comparison = super::worker(move || {
        if !work() {
            return Err(Issue::Stale);
        }
        let paths = resolve_app_paths(&app).map_err(|_paths| Issue::Unavailable)?;
        let root = paths.app_data_dir.join("kernels");
        let exe = get_core_exe_path(&app).map_err(|_exe| Issue::Unavailable)?;
        let bundled = BundledLaunch::verify(&paths.core_dir, &exe, &[], work.as_ref())
            .map_err(|_bundled| Issue::Build)?;
        let extension = receipt
            .lookup(&root)
            .map_err(|_receipt| Issue::Build)?
            .ok_or(Issue::MissingBuild)?
            .probe_native_if(work.as_ref())
            .map_err(|_probe| Issue::Probe)?;
        if extension.evidence.features() != &features {
            return Err(Issue::Build);
        }
        let path = ProbePath::compile(&source, node, &features).ok_or(Issue::Selection)?;
        if path.revision() != revision {
            return Err(Issue::Stale);
        }
        let scope = Scope {
            revision: path.revision(),
            source: path.source().clone(),
            network: base.network,
            target: TARGET.parse().map_err(|_url| Issue::Unavailable)?,
            timeout_ms: 3000,
        };
        let owner = ProcessOwner {
            run,
            operation: id.as_u64_pair().0,
            role: ProcessRole::Probe,
        };
        Ok(Arc::new(Comparison {
            root,
            bundled: Arc::new(bundled),
            extension: Arc::new(extension),
            path,
            scope,
            owner,
            active: work,
        }))
    })
    .await?;
    let result = comparison.run(tun).await;
    if !active() {
        return Err(Issue::Cancelled);
    }
    result.ok_or(Issue::Probe)
}

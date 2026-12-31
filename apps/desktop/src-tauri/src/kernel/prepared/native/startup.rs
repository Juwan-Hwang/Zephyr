//! Reconcile the previous session before admitting ordinary startup work.
//! The GUI thread never waits for a process, self-check or retry deadline.
use super::{
    crypto, install, user_stopped_since, AppHandle, Failure, Journal, Lifecycle, Resume, Store,
};
use crate::kernel::guard;
use crate::{
    core_manager::core::core_process::user_stop_count, kernel::supervisor::retry::RetryRequest,
};
use std::{path::Path, time::Duration};
use tauri::Manager as _;
use tokio::sync::watch;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Status {
    Checking,
    Ordinary,
    Extension,
    Stopped,
    Publication,
    HostRequired(u64, [u8; 16]),
    Repair,
    ProtectionUnavailable,
}

pub(crate) struct Startup(watch::Sender<Status>);

impl Startup {
    fn finish_reconciliation(&self, status: Status, stopped: impl FnOnce() -> bool) {
        // Even a missing journal can finish after Stop, before the UI has
        // submitted its first ordinary start and captured a fresh stop epoch.
        self.0.send_modify(|current| {
            *current = if status == Status::Ordinary && stopped() {
                Status::Stopped
            } else {
                status
            };
        });
    }

    fn protection_blocked(&self) -> bool {
        *self.0.borrow() == Status::ProtectionUnavailable
    }

    fn retry_protection(&self) -> bool {
        self.0.send_if_modified(|status| {
            if *status != Status::ProtectionUnavailable {
                return false;
            }
            *status = Status::Checking;
            true
        })
    }

    // Called under the settings lock, only after a host-owned confirmation.
    // A successful write still needs journal reconciliation, not Ordinary.
    fn release_requirement(
        &self,
        current: &mut crate::Settings,
        persist: impl FnOnce(&crate::Settings) -> Result<(), String>,
    ) -> Result<(), super::Issue> {
        if *self.0.borrow() == Status::Checking {
            return Err(super::Issue::Stale);
        }
        let blocked = self.protection_blocked();
        let mut next = current.clone();
        next.protect_during_disconnect = Some(false);
        persist(&next).map_err(|_io| super::Issue::Unavailable)?;
        if blocked {
            self.0.send_replace(Status::Checking);
        }
        *current = next;
        Ok(())
    }

    fn can_enter(&self) -> bool {
        matches!(
            *self.0.borrow(),
            Status::Ordinary | Status::Stopped | Status::Extension
        )
    }

    // After journal promotion there is no longer a rollback claim. A failed
    // publish must block managed handoffs as well as ordinary restarts.
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    pub(super) fn published(&self, result: std::io::Result<()>) -> std::io::Result<()> {
        self.0.send_replace(if result.is_ok() {
            Status::Ordinary
        } else {
            Status::Publication
        });
        result
    }
}

impl Default for Startup {
    fn default() -> Self {
        Self(watch::channel(Status::Checking).0)
    }
}

pub(crate) fn begin(app: &AppHandle, settings_authoritative: bool) {
    guard::restore_intent(app);
    start_reconciliation(app, settings_authoritative, user_stop_count(), None, false);
}

pub(crate) async fn retry_protection(app: &AppHandle, stop: u64) -> Result<bool, String> {
    if user_stopped_since(stop) || !app.state::<Startup>().retry_protection() {
        return Ok(false);
    }
    start_reconciliation(
        app,
        app.state::<crate::StartupPolicy>().authoritative,
        stop,
        None,
        true,
    );
    let gate = app.state::<Startup>();
    let _ordinary = settled(gate.0.subscribe(), false).await;
    if user_stopped_since(stop) {
        return Err(BLOCKED.to_owned());
    }
    if gate.protection_blocked() {
        return Err(PROTECTION_UNAVAILABLE.to_owned());
    }
    // A stopped journal still needs explicit start admission; a recovered
    // extension already owns its process and must not be launched twice.
    let recovered = *gate.0.borrow() == Status::Extension;
    Ok(recovered)
}

#[cfg(target_os = "linux")]
pub(crate) fn protection_required(app: &AppHandle) {
    // A rendered profile may request TUN even without a saved preference.
    app.state::<Startup>().0.send_if_modified(|status| {
        if *status != Status::Ordinary {
            return false;
        }
        *status = Status::ProtectionUnavailable;
        true
    });
}

fn start_reconciliation(
    app: &AppHandle,
    settings_authoritative: bool,
    stop_epoch: u64,
    expected: Option<Journal>,
    authorize_guard: bool,
) {
    let handle = app.clone();
    let worker = app.clone();
    tauri::async_runtime::spawn(async move {
        let task = tokio::task::spawn_blocking(move || {
            if guard::reconcile(&worker, authorize_guard.then_some(stop_epoch)).is_err() {
                return Ok(Status::ProtectionUnavailable);
            }
            reconcile(
                &worker,
                stop_epoch,
                settings_authoritative,
                expected.as_ref(),
            )
        });
        let status = match task.await {
            Ok(Ok(status)) => status,
            Ok(Err(Failure::Stopped)) => Status::Stopped,
            Ok(Err(_)) | Err(_) => Status::Repair,
        };
        handle
            .state::<Startup>()
            .finish_reconciliation(status, || user_stopped_since(stop_epoch));
        if matches!(status, Status::Repair | Status::Publication) {
            crate::backend_event::emit_to_main(
                &handle,
                "kernel-transition",
                serde_json::json!({"status": "recovery_failed"}),
            );
        }
    });
}

const PROTECTION_UNAVAILABLE: &str = "KERNEL_PROTECTION_UNAVAILABLE";

// The WebView can select a locale, never the contents of the consent dialog.
fn disconnect_warning(language: &str) -> String {
    let persistent = match language {
        "zh" => "以后启动或重新开启 TUN 时保护仍将关闭，直到你在内核页恢复自动保护。",
        "ja" => "カーネル画面で自動保護に戻すまで、再起動後も TUN の保護は無効です。",
        "ko" => "커널 화면에서 자동 보호를 복원할 때까지 다시 시작해도 TUN 보호가 꺼진 상태로 유지됩니다.",
        "ru" => "При следующих запусках защита TUN останется отключённой до восстановления автозащиты на странице ядра.",
        "es" => "La protección de TUN seguirá desactivada al reiniciar hasta que restaures la protección automática en la página del núcleo.",
        "fa" => "در اجراهای بعدی هم محافظت TUN خاموش می‌ماند تا محافظت خودکار را در صفحه هسته بازگردانید.",
        "tk" => "Ýadro sahypasynda awtomatik goragy dikeldýänçäňiz, täzeden işe girizilende hem TUN goragy öçük galar.",
        "my" => "ကာနယ်စာမျက်နှာတွင် အလိုအလျောက် ကာကွယ်မှုကို ပြန်မဖွင့်မချင်း ပြန်စချိန်တွင်လည်း TUN ကာကွယ်မှု ပိတ်ထားပါမည်။",
        "ar" => "ستظل حماية TUN معطلة عند إعادة التشغيل حتى تستعيد الحماية التلقائية من صفحة النواة.",
        "ur" => "کرنل کے صفحے پر خودکار تحفظ بحال کرنے تک دوبارہ آغاز پر بھی TUN کا تحفظ بند رہے گا۔",
        "sw" => "Ulinzi wa TUN utabaki umezimwa hata ukianzisha upya hadi urejeshe ulinzi wa kiotomatiki kwenye ukurasa wa kiini.",
        "tr" => "Çekirdek sayfasında otomatik korumayı geri yükleyene kadar TUN koruması yeniden başlatmalarda da kapalı kalır.",
        "vi" => "Bảo vệ TUN sẽ vẫn tắt khi khởi động lại cho đến khi bạn khôi phục bảo vệ tự động trên trang nhân.",
        _ => "Protection stays off on future starts, even when you enable TUN again, until you restore automatic protection on the kernel page.",
    };
    let warning = match language {
        "zh" => "要在本机解除 TUN 断线保护要求并继续启动吗？隧道断开时，流量可能绕过代理。",
        "ja" => "この端末で TUN 切断時の保護を必須とせずに起動を続けますか？トンネルが切断されると、通信がプロキシを経由しない場合があります。",
        "ko" => "이 기기에서 TUN 연결 해제 시 보호를 필수로 요구하지 않고 시작을 계속할까요? 터널 연결이 끊기면 트래픽이 프록시를 우회할 수 있습니다.",
        "ru" => "Отменить требование защиты при обрыве TUN на этом устройстве и продолжить запуск? При разрыве туннеля трафик может пойти в обход прокси.",
        "es" => "¿Quitar el requisito de protección ante desconexiones de TUN en este dispositivo y continuar el inicio? Si se desconecta el túnel, el tráfico podría salir sin pasar por el proxy.",
        "fa" => "الزام محافظت هنگام قطع TUN در این دستگاه برداشته شود و راه‌اندازی ادامه یابد؟ اگر تونل قطع شود، ممکن است ترافیک از پراکسی عبور نکند.",
        "tk" => "Bu enjamda TUN birikmesi kesilende gorag talaby aýrylsynmy we işe girizmek dowam etdirilsinmi? Tunel kesilse, trafik proksiden geçmän biler.",
        "my" => "ဤစက်တွင် TUN ချိတ်ဆက်မှု ပြတ်တောက်ချိန် ကာကွယ်မှု လိုအပ်ချက်ကို ဖယ်ရှားပြီး ဆက်လက်စတင်မလား။ ဥမင်လိုင်း ပြတ်တောက်ပါက ဒေတာများသည် ပရောက်စီကို မဖြတ်ဘဲ သွားနိုင်သည်။",
        "ar" => "هل تريد إلغاء اشتراط الحماية عند انقطاع TUN على هذا الجهاز ومتابعة التشغيل؟ قد تتجاوز حركة البيانات الوكيل إذا انقطع النفق.",
        "ur" => "کیا اس آلے پر TUN منقطع ہونے کی صورت میں تحفظ کی شرط ہٹا کر آغاز جاری رکھیں؟ اگر ٹنل منقطع ہو جائے تو ٹریفک پراکسی کو نظر انداز کر سکتی ہے۔",
        "sw" => "Uondoe sharti la ulinzi TUN inapokatika kwenye kifaa hiki na uendelee kuanzisha programu? Muunganisho wa handaki ukikatika, data inaweza kupita bila kutumia seva mbadala.",
        "tr" => "Bu cihazda TUN bağlantısı koptuğunda koruma zorunluluğu kaldırılsın ve başlatmaya devam edilsin mi? Tünel bağlantısı koparsa trafik proxy üzerinden geçmeyebilir.",
        "vi" => "Bỏ yêu cầu bảo vệ khi TUN ngắt kết nối trên thiết bị này và tiếp tục khởi động? Nếu đường hầm bị ngắt, lưu lượng có thể không đi qua proxy.",
        _ => "Disable the TUN disconnect protection requirement on this device and resume startup? Traffic may bypass the proxy if the tunnel disconnects.",
    };
    format!("{warning}\n\n{persistent}")
}

#[tauri::command]
pub(crate) async fn release_disconnect_requirement(
    window: tauri::WebviewWindow,
    app: AppHandle,
    language: String,
) -> Result<bool, super::Issue> {
    use super::{Issue, Previews};
    use std::sync::Arc;
    use tauri_plugin_dialog::{DialogExt as _, MessageDialogButtons};

    super::super::require_main(&window)?;
    let picker = Arc::clone(&app.state::<Previews>().picker)
        .try_lock_owned()
        .map_err(|_busy| Issue::Busy)?;
    if !app.state::<Startup>().protection_blocked() && !guard::pending() {
        return Err(Issue::Stale);
    }
    let stop = user_stop_count();
    let host = app.clone();
    let warning = disconnect_warning(&language);
    let confirmed = super::super::worker(move || {
        Ok(host
            .dialog()
            .message(warning)
            .title("Zephyr")
            .buttons(MessageDialogButtons::OkCancel)
            .blocking_show())
    })
    .await?;
    if !confirmed {
        return Ok(false);
    }
    super::super::require_main(&window)?;
    super::super::worker(move || {
        let _start = crate::core_manager::core::CORE_START_LOCK
            .try_lock()
            .map_err(|_busy| Issue::Busy)?;
        let gate = app.state::<Startup>();
        let blocked = gate.protection_blocked();
        if *gate.0.borrow() == Status::Checking
            || (!blocked && !guard::pending())
            || user_stopped_since(stop)
        {
            return Err(Issue::Stale);
        }
        // Commit consent first. A crash before host cleanup leaves the marker
        // in place so reconciliation can finish the same release.
        let settings = app.state::<crate::SettingsState>();
        let mut current = settings.0.lock().map_err(|_lock| Issue::Unavailable)?;
        gate.release_requirement(&mut current, |next| crate::persist_settings(&app, next))?;
        drop(current);
        if guard::release(&app).is_err() {
            if blocked {
                gate.0.send_replace(Status::ProtectionUnavailable);
            }
            return Err(Issue::Unavailable);
        }
        drop(picker);
        if blocked {
            start_reconciliation(&app, true, stop, None, false);
        }
        Ok(true)
    })
    .await
}

fn save_automatic(
    current: &mut crate::Settings,
    running_without_device: bool,
    persist: impl FnOnce(&crate::Settings) -> Result<(), String>,
) -> Result<(), &'static str> {
    if current.protect_during_disconnect != Some(false)
        || (running_without_device && current.tun_enabled == Some(true))
    {
        return Err(guard::UNAVAILABLE);
    }
    let mut next = current.clone();
    next.protect_during_disconnect = None;
    persist(&next).map_err(|_io| guard::UNAVAILABLE)?;
    *current = next;
    Ok(())
}

// Only for restoring the automatic policy. An ordinary audited delivery is
// evidence about this launch, not a system-wide observation of TUN state.
pub(in crate::kernel) fn restore_tun(
    core: &crate::core_manager::CoreData,
    expected: &crate::kernel::commands::ExpectedRun,
) -> Result<Option<bool>, super::Issue> {
    use super::Issue;
    use crate::kernel::commands::SessionHint;
    if !matches!(SessionHint::sample(core), Some(SessionHint::Active { run }) if expected.matches(run))
    {
        return Err(Issue::Stale);
    }
    let published = core.runtime_facts().tun_enabled;
    let Some(session) = core.extension_session() else {
        return Ok(published.confirmed());
    };
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    if let crate::core_manager::core::session::Mode::Managed {
        binding, audited, ..
    } = &session.mode
    {
        use zephyr_kernel::control::Fact;
        if core.kernel() != zephyr_kernel::KernelKind::SingBox
            || *binding.build != audited.build().identity
            || session.owner.run.durable().ok() != Some(session.snapshot.run)
            || !core
                .process()
                .is_some_and(|child| child.managed_current(session.owner, audited))
        {
            return Err(Issue::Stale);
        }
        if !binding.elevated
            && published == Fact::Expected(false)
            && audited.private_tun().is_none()
            && audited.loopback_bindings().is_some()
        {
            return Ok(Some(false));
        }
        if binding.elevated
            && published == Fact::Observed(true)
            && crate::kernel::providers::hosted_tun(audited).is_some()
        {
            return Ok(Some(true));
        }
    }
    Err(Issue::Unconfirmed)
}

#[tauri::command]
pub(crate) async fn restore_disconnect_protection(
    window: tauri::WebviewWindow,
    app: AppHandle,
    run: Option<crate::kernel::commands::ExpectedRun>,
    expected_instance: u64,
) -> Result<(), super::Issue> {
    use super::{CoreState, Issue, Previews};
    use crate::core_manager::core::{subscription, tun_manager, CORE_START_LOCK};
    use crate::kernel::{commands::SessionHint, supervisor::network};

    super::super::require_main(&window)?;
    let stop = user_stop_count();
    let picker = std::sync::Arc::clone(&app.state::<Previews>().picker)
        .try_lock_owned()
        .map_err(|_busy| Issue::Busy)?;
    let start = CORE_START_LOCK.try_lock().map_err(|_busy| Issue::Busy)?;
    let mode = subscription::lock_mode_for_user()
        .await
        .map_err(|_busy| Issue::Busy)?;
    super::super::worker(move || {
        let _locks = (picker, start, mode);
        let _config = crate::config_manager::lock_run_config_within(Duration::from_secs(3))
            .map_err(|_busy| Issue::Busy)?;
        let state = app.state::<CoreState>();
        let settings = app.state::<crate::SettingsState>();
        let revision = network::awake_revision().ok_or(Issue::Stale)?;
        let current = || {
            if user_stopped_since(stop)
                || !network::awake_at(revision)
                || super::super::require_main(&window).is_err()
                || tun_manager::is_tun_toggling()
                || !app.state::<Startup>().can_enter()
                || !settings
                    .0
                    .try_lock()
                    .is_ok_and(|s| s.protect_during_disconnect == Some(false))
            {
                return Err(Issue::Stale);
            }
            let core = state.0.try_lock().map_err(|_busy| Issue::Busy)?;
            if core.instance_revision() != expected_instance {
                return Err(Issue::Stale);
            }
            if let Some(expected) = &run {
                return restore_tun(&core, expected);
            }
            if SessionHint::sample(&core) != Some(SessionHint::Stopped)
                || core.last_port().is_some()
                || core.extension_session().is_some()
            {
                return Err(Issue::Stale);
            }
            drop(core);
            Ok(None)
        };
        let published = current()?;
        if run.is_none() && !stopped_reset_allowed(&app) {
            return Err(Issue::Stale);
        }
        let mut device = None;
        #[cfg(any(windows, target_os = "macos"))]
        let mut tunnel = None;
        if run.is_some() {
            let core = state.0.try_lock().map_err(|_busy| Issue::Busy)?;
            let child = core.process().ok_or(Issue::Stale)?;
            let peer = child.primary_peer(core.run_ref().ok_or(Issue::Stale)?);
            let owner = child.identity().ok_or(Issue::Stale)?;
            #[cfg(target_os = "linux")]
            let controller = core
                .extension_session()
                .is_none()
                .then(|| (core.last_port(), core.last_secret().to_owned()));
            drop(core);
            #[cfg(target_os = "linux")]
            let observed = match controller {
                Some((port, secret)) if peer.current() => {
                    crate::prism::pipeline::confirmed_tun_enabled(
                        port.ok_or(Issue::Stale)?,
                        &secret,
                    )
                }
                Some(_) => return Err(Issue::Stale),
                None => published,
            };
            #[cfg(not(target_os = "linux"))]
            let observed = published;
            if observed.ok_or(Issue::Unconfirmed)? {
                if !peer.current() {
                    return Err(Issue::Stale);
                }
                #[cfg(any(windows, target_os = "macos"))]
                {
                    if !tokio::runtime::Handle::current().block_on(peer.tunnel_current()) {
                        return Err(Issue::Unconfirmed);
                    }
                    tunnel = Some(peer);
                }
                device = Some(owner);
            }
        }
        let confirm = || {
            #[cfg(any(windows, target_os = "macos"))]
            {
                tunnel.is_some_and(|peer| {
                    tokio::runtime::Handle::current().block_on(peer.tunnel_current())
                })
            }
            #[cfg(not(any(windows, target_os = "macos")))]
            {
                cfg!(target_os = "linux")
            }
        };
        guard::restore_automatic(
            &app,
            device,
            || current() == Ok(published),
            confirm,
            || {
                let mut policy = settings.0.try_lock().map_err(|_busy| guard::UNAVAILABLE)?;
                save_automatic(&mut policy, run.is_some() && device.is_none(), |next| {
                    crate::persist_settings(&app, next)
                })?;
                let blocked = run.is_none() && policy.requires_system_guard();
                drop(policy);
                if blocked {
                    app.state::<Startup>()
                        .0
                        .send_replace(Status::ProtectionUnavailable);
                }
                Ok(())
            },
        )
        .map_err(|_error| Issue::Unavailable)
    })
    .await
}

pub(crate) fn require_network(app: &AppHandle) -> Result<(), &'static str> {
    let settings = app.state::<crate::SettingsState>();
    let strict = settings
        .0
        .lock()
        .map_err(|_lock| "KERNEL_SETTINGS_UNAVAILABLE")?
        .requires_system_guard();
    if strict || guard::pending() {
        return guard::verify();
    }
    Ok(())
}

pub(crate) async fn require_network_async(app: &AppHandle) -> Result<(), &'static str> {
    let host = app.clone();
    tokio::task::spawn_blocking(move || require_network(&host))
        .await
        .map_err(|_worker| PROTECTION_UNAVAILABLE)?
}

/// Recheck before initiating desktop traffic, not when admitting the local
/// recovery work that can restore the tunnel. Route evidence supplements the OS guard.
pub(crate) async fn require_outbound(app: &AppHandle) -> Result<(), &'static str> {
    require_network_async(app).await?;
    #[cfg(any(windows, target_os = "macos"))]
    {
        use crate::{core_manager::core::tun_manager, kernel::supervisor::network};
        const DISCONNECTED: &str = "KERNEL_TUN_UNCONFIRMED";
        let policy = || {
            let settings = app.state::<crate::SettingsState>();
            let guard = settings.0.lock().map_err(|_lock| DISCONNECTED)?;
            Ok::<_, &'static str>((guard.check_tun_outbound(), guard.tun_enabled))
        };
        let (enabled, tun) = policy()?;
        if !enabled {
            return Ok(());
        }
        if tun_manager::is_tun_toggling() {
            return Err(DISCONNECTED);
        }
        if tun == Some(true) {
            let revision = network::awake_revision().ok_or(DISCONNECTED)?;
            let state = app.state::<super::CoreState>();
            let capture = || {
                let core = state.0.try_lock().ok()?;
                if core.runtime_reload_unconfirmed() {
                    return None;
                }
                let run = core.run_ref()?;
                Some((run, core.process()?.primary_peer(run)))
            };
            let (run, peer) = capture().ok_or(DISCONNECTED)?;
            if !peer.tunnel_current().await
                || !network::awake_at(revision)
                || !capture().is_some_and(|(current, _)| current == run)
                || tun_manager::is_tun_toggling()
                || policy()? != (enabled, tun)
            {
                return Err(DISCONNECTED);
            }
        }
    }
    Ok(())
}

const TUN_CHOICE: &str = "KERNEL_TUN_CHOICE_REQUIRED";

// The previous macOS client persisted an affirmative request for a root
// tunnel. It grants no privileges, but must not silently become TUN off.
pub(crate) fn require_local_policy(settings: &crate::Settings) -> Result<(), &'static str> {
    if cfg!(target_os = "macos") && settings.tun_enabled == Some(true) {
        return Err(TUN_CHOICE);
    }
    Ok(())
}

fn accept_local_policy(
    settings: &mut crate::Settings,
    persist: impl FnOnce(&crate::Settings) -> Result<(), String>,
) -> Result<(), String> {
    if settings.tun_enabled != Some(true) || settings.requires_system_guard() {
        return Err(TUN_CHOICE.to_owned());
    }
    let mut next = settings.clone();
    next.tun_enabled = Some(false);
    persist(&next)?;
    *settings = next;
    Ok(())
}

fn local_warning(language: &str) -> &'static str {
    match language {
        "zh" => "关闭已保存的 TUN 设置并以普通模式启动吗？未使用代理的流量可能直连。取消将保留原设置并保持停机。",
        "ja" => "保存した TUN 設定をオフにして通常起動しますか？プロキシを使わない通信は直接接続される場合があります。",
        "ko" => "저장된 TUN 설정을 끄고 일반 모드로 시작할까요? 프록시를 사용하지 않는 트래픽은 직접 연결될 수 있습니다.",
        "ru" => "Отключить сохранённую настройку TUN и запустить обычный режим? Трафик вне прокси может идти напрямую.",
        "es" => "¿Desactivar la opción TUN guardada e iniciar en modo normal? El tráfico sin proxy podría salir directamente.",
        "fa" => "تنظیم ذخیره‌شدهٔ TUN غیرفعال و برنامه در حالت عادی اجرا شود؟ ترافیک بدون پراکسی ممکن است مستقیم ارسال شود.",
        "tk" => "Saklanan TUN sazlamasyny öçürip, adaty tertipde başlatmalymy? Proksisiz trafik göni gidip biler.",
        "my" => "သိမ်းထားသော TUN ကို ပိတ်ပြီး ပုံမှန်အတိုင်း စတင်မလား။ ပရောက်စီမသုံးသည့် ဒေတာသည် တိုက်ရိုက်သွားနိုင်သည်။",
        "ar" => "هل تريد تعطيل إعداد TUN المحفوظ والبدء بالوضع العادي؟ قد تمر حركة البيانات التي لا تستخدم الوكيل مباشرةً.",
        "ur" => "محفوظ کردہ TUN بند کر کے عام موڈ میں شروع کریں؟ پراکسی کے بغیر ٹریفک براہ راست جا سکتی ہے۔",
        "sw" => "Uzime mpangilio wa TUN uliohifadhiwa na kuanza kwa hali ya kawaida? Trafiki isiyotumia proksi inaweza kwenda moja kwa moja.",
        "tr" => "Kayıtlı TUN ayarı kapatılıp normal modda başlatılsın mı? Vekil sunucu kullanmayan trafik doğrudan gidebilir.",
        "vi" => "Tắt cài đặt TUN đã lưu và khởi động ở chế độ thường? Lưu lượng không dùng proxy có thể đi trực tiếp.",
        _ => "Turn off the saved TUN setting and start in ordinary mode? Traffic outside the proxy may connect directly. Cancel to stay stopped and keep the setting.",
    }
}

#[tauri::command]
pub(crate) async fn accept_ordinary_start(
    window: tauri::WebviewWindow,
    app: AppHandle,
    language: String,
) -> Result<bool, String> {
    use crate::core_manager::core::{subscription, CORE_START_LOCK};
    use tauri_plugin_dialog::{DialogExt as _, MessageDialogButtons};
    super::super::require_main(&window).map_err(|_window| TUN_CHOICE)?;
    let _picker = std::sync::Arc::clone(&app.state::<super::Previews>().picker)
        .try_lock_owned()
        .map_err(|_busy| TUN_CHOICE)?;
    let stop = user_stop_count();
    let status = *app.state::<Startup>().0.borrow();
    if !cfg!(target_os = "macos")
        || !matches!(
            status,
            Status::Ordinary | Status::Stopped | Status::Extension
        )
    {
        return Err(TUN_CHOICE.to_owned());
    }
    let slot = app.state::<super::CoreState>();
    let idle = || {
        let core = slot.0.lock().map_err(|_lock| TUN_CHOICE)?;
        if core.process().is_some()
            || core.started_at().is_some()
            || core.run_ref().is_some()
            || core.runtime_reload_unconfirmed()
            || user_stopped_since(stop)
        {
            return Err(TUN_CHOICE);
        }
        Ok(core.instance_revision())
    };
    let instance = idle()?;
    let selected = {
        let state = app.state::<crate::SettingsState>();
        let current = state.0.lock().map_err(|_lock| TUN_CHOICE)?;
        if require_local_policy(&current).is_ok() || current.requires_system_guard() {
            return Err(TUN_CHOICE.to_owned());
        }
        current.last_config.clone()
    };
    let host = app.clone();
    let confirmed = tokio::task::spawn_blocking(move || {
        host.dialog()
            .message(local_warning(&language))
            .title("Zephyr")
            .buttons(MessageDialogButtons::OkCancel)
            .blocking_show()
    })
    .await
    .map_err(|_worker| TUN_CHOICE)?;
    if !confirmed {
        return Ok(false);
    }
    super::super::require_main(&window).map_err(|_window| TUN_CHOICE)?;
    let _start = CORE_START_LOCK.try_lock().map_err(|_busy| TUN_CHOICE)?;
    let _mode = subscription::lock_mode_for_user().await?;
    let _files = crate::prism::pipeline::RUN_CONFIG_LOCK
        .try_lock()
        .map_err(|_busy| TUN_CHOICE)?;
    if idle()? != instance || *app.state::<Startup>().0.borrow() != status {
        return Err(TUN_CHOICE.to_owned());
    }
    let state = app.state::<crate::SettingsState>();
    let mut current = state.0.lock().map_err(|_lock| TUN_CHOICE)?;
    if current.last_config != selected || user_stopped_since(stop) {
        return Err(TUN_CHOICE.to_owned());
    }
    accept_local_policy(&mut current, |next| crate::persist_settings(&app, next))?;
    drop(current);
    Ok(true)
}

/// Only wait outside lifecycle ownership. A failed worker must not authorize
/// ordinary startup by merely dropping the sender.
pub(crate) async fn wait_for_scheduler(app: &AppHandle) -> bool {
    settled(app.state::<Startup>().0.subscribe(), true).await
}

async fn settled(mut rx: watch::Receiver<Status>, scheduler: bool) -> bool {
    let result = rx
        .wait_for(|state| {
            *state != Status::Checking
                && (!scheduler
                    || !matches!(
                        state,
                        Status::Repair
                            | Status::Publication
                            | Status::HostRequired(..)
                            | Status::ProtectionUnavailable
                    ))
        })
        .await;
    matches!(result, Ok(status) if *status == Status::Ordinary
        || (scheduler && matches!(*status, Status::Stopped | Status::Extension)))
}

const BLOCKED: &str = "Kernel requires a prepared handoff or recovery";
const PUBLICATION_BLOCKED: &str = "KERNEL_PUBLICATION_BLOCKED";
const HOST_REQUIRED: &str = "KERNEL_TUN_AUTH_REQUIRED";

pub(crate) async fn wait_for_ordinary(app: &AppHandle) -> Result<(), String> {
    let gate = app.state::<Startup>();
    if settled(gate.0.subscribe(), false).await {
        Ok(())
    } else if gate.protection_blocked() {
        Err(PROTECTION_UNAVAILABLE.to_owned())
    } else if *gate.0.borrow() == Status::Publication {
        Err(PUBLICATION_BLOCKED.to_owned())
    } else if matches!(*gate.0.borrow(), Status::HostRequired(..)) {
        Err(HOST_REQUIRED.to_owned())
    } else {
        Err(BLOCKED.to_owned())
    }
}

pub(crate) fn is_ordinary(app: &AppHandle) -> bool {
    app.try_state::<Startup>()
        .is_some_and(|gate| *gate.0.borrow() == Status::Ordinary)
}

// A device handoff returns an observing receipt. Keep its policy immutable
// until the trial has published or rolled back; the writer rechecks the run.
pub(crate) async fn wait_for_device_publish(app: &AppHandle) -> bool {
    let mut rx = app.state::<Startup>().0.subscribe();
    let result = tokio::time::timeout(
        Duration::from_secs(30),
        rx.wait_for(|status| *status != Status::Extension),
    )
    .await;
    matches!(result, Ok(Ok(status)) if *status == Status::Ordinary)
}

pub(crate) fn stopped_reset_allowed(app: &AppHandle) -> bool {
    let status = *app.state::<Startup>().0.borrow();
    if !matches!(
        status,
        Status::Stopped | Status::Ordinary | Status::Extension
    ) {
        return false;
    }
    let Ok(home) = install::root(app) else {
        return false;
    };
    match Store::existing(&home) {
        Ok(None) => status != Status::Extension,
        Ok(Some(store)) => {
            store.require_retired().is_ok()
                && store.read().is_ok_and(|journal| {
                    journal.pending_start().is_none()
                        && journal.active().is_none()
                        && matches!(journal.resume(), Resume::Stopped | Resume::Normal)
                })
        }
        Err(_) => false,
    }
}

pub(crate) fn require_ordinary(app: &AppHandle) -> Result<(), String> {
    is_ordinary(app)
        .then_some(())
        .ok_or_else(|| BLOCKED.to_owned())
}

// A same-session Stop may leave the startup gate at Extension. Neither
// that gate nor an empty process slot alone proves a deliberate stop.
pub(crate) struct StoppedStart {
    status: Status,
    stop: u64,
    journal: Journal,
}

impl StoppedStart {
    pub(crate) fn capture(app: &AppHandle, stop: u64) -> Result<Self, String> {
        let status = *app.state::<Startup>().0.borrow();
        if !matches!(status, Status::Stopped | Status::Extension) || user_stopped_since(stop) {
            return Err(BLOCKED.to_owned());
        }
        require_network(app)?;
        let home = install::root(app).map_err(|_paths| BLOCKED)?;
        let mut store = Store::acquire(&home).map_err(|_io| BLOCKED)?;
        store.require_retired().map_err(|_io| BLOCKED)?;
        // Fold the marker into a durable veto, never clear that veto here.
        let journal = store.reconcile_stop().map_err(|_io| BLOCKED)?;
        if journal.pending_start().is_some()
            || journal.active().is_some_and(|transition| {
                transition.stage == zephyr_kernel::recovery::Stage::Publishing
            })
            || !(journal.resume() == Resume::Stopped
                || (status == Status::Stopped
                    && journal.resume() == Resume::Normal
                    && journal.active().is_none()))
        {
            return Err(BLOCKED.to_owned());
        }
        let intent = Self {
            status,
            stop,
            journal,
        };
        intent.confirm(app)?;
        Ok(intent)
    }

    pub(crate) fn confirm(&self, app: &AppHandle) -> Result<(), String> {
        if *app.state::<Startup>().0.borrow() != self.status || user_stopped_since(self.stop) {
            return Err(BLOCKED.to_owned());
        }
        require_network(app).map_err(str::to_owned)
    }

    // Only for the checked ordinary launch, after reacquiring lifecycle
    // ownership. Managed launches consume the veto via reserve_after_stop.
    pub(crate) fn admit(&self, app: &AppHandle) -> Result<(), String> {
        let home = install::root(app).map_err(|_paths| BLOCKED)?;
        let mut store = Store::acquire(&home).map_err(|_io| BLOCKED)?;
        store.require_retired().map_err(|_io| BLOCKED)?;
        if store.read().map_err(|_io| BLOCKED)? != self.journal
            || store.stop_requested().map_err(|_io| BLOCKED)?
        {
            return Err(BLOCKED.to_owned());
        }
        self.confirm(app)?;
        if self.journal.resume() == Resume::Stopped {
            let started = store
                .update(&self.journal, Journal::start_after_stop)
                .map_err(|_io| BLOCKED)?;
            if user_stopped_since(self.stop) {
                store
                    .update(&started, Journal::stop)
                    .map_err(|_io| BLOCKED)?;
                return Err(BLOCKED.to_owned());
            }
        }
        ordinary(app);
        Ok(())
    }
}

pub(in crate::kernel::prepared) fn can_enter(app: &AppHandle) -> bool {
    app.state::<Startup>().can_enter()
}

pub(in crate::kernel::prepared) fn handoff(app: &AppHandle) {
    app.state::<Startup>().0.send_replace(Status::Extension);
}

pub(super) fn ordinary(app: &AppHandle) {
    app.state::<Startup>().0.send_replace(Status::Ordinary);
}

/// Called with the writer and lifecycle guards still held. Release the
/// transition only after the verified ordinary generation was published.
pub(in crate::kernel::prepared) fn released(
    app: &AppHandle,
    store: &mut Store,
    restored: Option<zephyr_kernel::recovery::Snapshot>,
) -> Result<(), Failure> {
    if let Some(snapshot) = restored {
        if store.stop_requested().map_err(|_io| Failure::Frozen)? {
            return Err(Failure::Stopped);
        }
        let journal = store.read().map_err(|_io| Failure::Frozen)?;
        store
            .update(&journal, |j| j.release_restored(snapshot))
            .map_err(|_io| Failure::Frozen)?;
        ordinary(app);
    }
    Ok(())
}

fn open(home: &Path) -> Result<Option<(Store, Journal)>, Failure> {
    for _ in 0..60 {
        match Store::startup(home) {
            Ok(value) => return Ok(value),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => break,
        }
    }
    Err(Failure::Frozen)
}

// A desktop grant ends with its GUI process. Only an already verified
// elevated binding can pause reconciliation here, before any retry charge.
fn host_gate(journal: &Journal, authorized: bool) -> Option<Status> {
    if !cfg!(target_os = "macos") || authorized {
        return None;
    }
    let target = journal.active()?.change.target;
    Some(Status::HostRequired(journal.revision(), target.id))
}

fn pending_host(app: &AppHandle, stop: u64, status: Status) -> Result<Journal, String> {
    require_network(app)?;
    super::admission::desktop(app).map_err(|_guard| HOST_REQUIRED)?;
    let home = install::root(app).map_err(|_paths| HOST_REQUIRED)?;
    let mut store = Store::existing(&home)
        .map_err(|_io| HOST_REQUIRED)?
        .ok_or(HOST_REQUIRED)?;
    store.require_retired().map_err(|_live| HOST_REQUIRED)?;
    let journal = store.reconcile_stop().map_err(|_io| HOST_REQUIRED)?;
    if journal.resume() == Resume::Stopped {
        app.state::<Startup>().0.send_if_modified(|current| {
            if *current != status {
                return false;
            }
            *current = Status::Stopped;
            true
        });
        return Err(BLOCKED.to_owned());
    }
    let slot = app.state::<super::CoreState>();
    let core = slot.0.lock().map_err(|_lock| HOST_REQUIRED)?;
    if core.instance_revision() != 0
        || core.process().is_some()
        || core.run_ref().is_some()
        || core.started_at().is_some()
        || core.runtime_reload_unconfirmed()
    {
        return Err(HOST_REQUIRED.to_owned());
    }
    drop(core);
    if host_gate(&journal, false) != Some(status)
        || *app.state::<Startup>().0.borrow() != status
        || user_stopped_since(stop)
        || store.stop_requested().map_err(|_io| HOST_REQUIRED)?
    {
        return Err(HOST_REQUIRED.to_owned());
    }
    Ok(journal)
}

pub(crate) async fn retry_host(
    window: &tauri::WebviewWindow,
    app: &AppHandle,
    stop: u64,
) -> Result<bool, String> {
    let gate = app.state::<Startup>();
    let status = *gate.0.borrow();
    if !matches!(status, Status::HostRequired(..)) {
        return Ok(false);
    }
    let _picker = std::sync::Arc::clone(&app.state::<super::Previews>().picker)
        .try_lock_owned()
        .map_err(|_busy| HOST_REQUIRED)?;
    super::super::require_main(window).map_err(|_window| HOST_REQUIRED)?;
    let handle = app.clone();
    let expected = tokio::task::spawn_blocking(move || {
        let pending = pending_host(&handle, stop, status)?;
        #[cfg(target_os = "macos")]
        super::admission::authorize_host().map_err(|_denied| HOST_REQUIRED)?;
        if pending_host(&handle, stop, status)? != pending {
            return Err(HOST_REQUIRED.to_owned());
        }
        Ok(pending)
    })
    .await
    .map_err(|_worker| HOST_REQUIRED)??;
    super::super::require_main(window).map_err(|_window| HOST_REQUIRED)?;
    if !gate.0.send_if_modified(|current| {
        if *current != status || user_stopped_since(stop) {
            return false;
        }
        *current = Status::Checking;
        true
    }) {
        return Err(HOST_REQUIRED.to_owned());
    }
    start_reconciliation(app, true, stop, Some(expected), false);
    let _ordinary = settled(gate.0.subscribe(), false).await;
    if user_stopped_since(stop) || !matches!(*gate.0.borrow(), Status::Extension | Status::Ordinary)
    {
        return Err(BLOCKED.to_owned());
    }
    Ok(true)
}

fn reconcile(
    app: &AppHandle,
    stop_epoch: u64,
    settings_authoritative: bool,
    expected: Option<&Journal>,
) -> Result<Status, Failure> {
    let home = install::root(app).map_err(|_paths| Failure::Frozen)?;
    let Some((writer, journal)) = open(&home)? else {
        if expected.is_some() {
            return Err(Failure::Stale);
        }
        return Ok(Status::Ordinary);
    };
    if expected.is_some_and(|approved| *approved != journal) {
        return Err(if journal.resume() == Resume::Stopped {
            Failure::Stopped
        } else {
            Failure::Stale
        });
    }
    match journal.resume() {
        Resume::Normal if journal.active().is_none() => return Ok(Status::Ordinary),
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        Resume::Repair | Resume::Stopped
            if journal.active().is_some_and(|transition| {
                transition.stage == zephyr_kernel::recovery::Stage::Publishing
            }) =>
        {
            if !settings_authoritative {
                return Err(Failure::Frozen);
            }
            if journal.resume() == Resume::Stopped || user_stopped_since(stop_epoch) {
                return Ok(Status::Publication);
            }
            let mut store = writer;
            return Ok(
                if finish_publication(app, &mut store, &journal, stop_epoch).is_ok() {
                    Status::Ordinary
                } else {
                    Status::Publication
                },
            );
        }
        Resume::Stopped => return Ok(Status::Stopped),
        Resume::Repair | Resume::Discard(_) => return Err(Failure::Frozen),
        Resume::Normal | Resume::RollBack | Resume::VerifyTarget | Resume::VerifyRestore(_) => {}
    }
    if !settings_authoritative {
        return Err(Failure::Frozen);
    }
    let stopping = || user_stopped_since(stop_epoch);
    if stopping() {
        return Err(Failure::Stopped);
    }
    // The sealed image decides which launch policy to recheck at admission.
    super::admission::desktop(app).map_err(|_permission| Failure::Frozen)?;
    let key = crypto::kernel_snapshot_key().ok_or(Failure::Frozen)?;
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    let mut store = writer;
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    let store = writer;
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    if let Some(status) = recover_ordinary(
        app,
        &mut store,
        &journal,
        &key,
        &stopping,
        expected.is_some(),
    )? {
        return Ok(status);
    }
    let host = host_gate(&journal, expected.is_some());
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    let interrupted = (journal.resume() != Resume::Normal).then(|| journal.clone());
    let request = if journal.resume() == Resume::Normal {
        RetryRequest::startup(&store, journal, &key)?
    } else {
        RetryRequest::interrupted(&store, journal)?
    };
    drop(store);
    if let Some(due) = request.due() {
        std::thread::sleep(due.saturating_duration_since(std::time::Instant::now()));
    }
    let lease = Store::existing(&home)
        .map_err(|_io| Failure::Frozen)?
        .ok_or(Failure::Stale)?;
    let active = || !stopping();
    let fallback = request.cold_fallback();
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    let pending = request
        .image()
        .map(|image| lease.scheduled_source(&key, image.id))
        .transpose()
        .map_err(|_io| Failure::Frozen)?
        .flatten();
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    let mut requeue = None;
    let mut waiting = None;
    let prepared = request.prepare_cold(
        lease,
        &home,
        &key,
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        |binding| {
            let mut access = || {
                let Some(saved) = &pending else {
                    return super::super::cold::access(app, binding, &active);
                };
                let (access, changed) =
                    super::super::refresh::resume(app, binding, saved, &active)?;
                requeue = changed.then(|| binding.clone());
                Ok(access)
            };
            // A crash may have happened on either side of the settings write.
            // An already authorized predecessor needs no target authority.
            let policy = match &interrupted {
                Some(original) => access().or_else(|_denied| {
                    reverse_activation(app, original, &home, &key, binding, &active)?;
                    access()
                })?,
                None => access()?,
            };
            if binding.elevated && host.is_some() {
                waiting = host;
                return Err(std::io::ErrorKind::PermissionDenied.into());
            }
            Ok(policy)
        },
        &active,
    );
    if let Some(status) = waiting {
        return Ok(status);
    }
    let plan = prepared?;
    let lifecycle = tokio::runtime::Handle::current()
        .block_on(Lifecycle::acquire(app))
        .map_err(|_lock| Failure::Frozen)?;
    let mut writer = Store::existing(&home)
        .map_err(|_io| Failure::Frozen)?
        .ok_or(Failure::Stale)?;
    writer.require_retired().map_err(|_io| Failure::Frozen)?;
    super::admission::desktop(app).map_err(|_permission| Failure::Frozen)?;
    super::exit::Admission {
        app,
        lifecycle: &lifecycle,
        stop_epoch,
        revision: 0,
    }
    .launch(plan, &mut writer, None, fallback)?;
    // Admission owns the lifecycle through publication, including the
    // blocking readiness proof. Release the writer before the start guard.
    drop(writer);
    drop(lifecycle);
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    if let Some(binding) = requeue {
        super::super::refresh::requeue(app, &binding);
    }
    Ok(Status::Extension)
}

/// Only an explicit main-window start may retry a frozen publication. Do
/// not run general crash recovery or grant a launch as part of this repair.
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub(crate) async fn retry_publication(app: &AppHandle, stop: u64) -> Result<(), String> {
    if *app.state::<Startup>().0.borrow() != Status::Publication {
        return Ok(());
    }
    let host = app.clone();
    tokio::task::spawn_blocking(move || {
        let home = install::root(&host).map_err(|_paths| Failure::Frozen)?;
        let mut store = Store::existing(&home)
            .map_err(|_io| Failure::Frozen)?
            .ok_or(Failure::Frozen)?;
        let gate = host.state::<Startup>();
        if *gate.0.borrow() != Status::Publication || user_stopped_since(stop) {
            return Err(Failure::Stale);
        }
        store.require_retired().map_err(|_live| Failure::Frozen)?;
        let journal = store.reconcile_stop().map_err(|_io| Failure::Frozen)?;
        finish_publication(&host, &mut store, &journal, stop)?;
        gate.0.send_replace(Status::Stopped);
        Ok(())
    })
    .await
    .map_err(|_join| PUBLICATION_BLOCKED)?
    .map_err(|_failure| PUBLICATION_BLOCKED.to_owned())
}

/// The previous process proved stability before committing this record.
/// Finish the file transaction only; ordinary startup owns any new launch.
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
fn finish_publication(
    app: &AppHandle,
    store: &mut Store,
    journal: &Journal,
    stop: u64,
) -> Result<(), Failure> {
    use super::super::cold;
    use crate::core_manager::{core::core_process::get_core_exe_path, resolve_app_paths};
    use crate::kernel::supervisor::bundled::Binding;
    use zephyr_kernel_install::recovery::BundledLaunch;
    let stopping = || user_stopped_since(stop);
    let transition = journal.active().ok_or(Failure::Frozen)?;
    if transition.stage != zephyr_kernel::recovery::Stage::Publishing || stopping() {
        return Err(Failure::Frozen);
    }
    require_network(app).map_err(|_guard| Failure::Frozen)?;
    super::admission::desktop(app).map_err(|_permission| Failure::Frozen)?;
    let key = crypto::kernel_snapshot_key().ok_or(Failure::Frozen)?;
    let paths = resolve_app_paths(app).map_err(|_paths| Failure::Frozen)?;
    let exe = get_core_exe_path(app).map_err(|_exe| Failure::Frozen)?;
    let profile = app
        .state::<crate::SettingsState>()
        .0
        .try_lock()
        .map_err(|_lock| Failure::Frozen)?
        .last_config
        .clone()
        .ok_or(Failure::Frozen)?;
    let active = || !stopping() && matches!(store.stop_requested(), Ok(false));
    let launch = BundledLaunch::verify(&paths.core_dir, &exe, &[], &active)
        .map_err(|_binary| Failure::Frozen)?;
    let (edit, publish) =
        Binding::publication(store, &key, launch.into(), transition, &profile, &active)
            .map_err(|_seal| Failure::Frozen)?;
    let source = cold::source(&paths.profiles_dir, &profile, edit.source_revision, &active)
        .map_err(|_source| Failure::Frozen)?;
    let lifecycle = tokio::runtime::Handle::current()
        .block_on(Lifecycle::acquire(app))
        .map_err(|_lock| Failure::Frozen)?;
    lifecycle.admit_retry(|| {
        let state = app.state::<crate::core_manager::CoreState>();
        let slot = state.0.lock().map_err(|_lock| Failure::Frozen)?;
        if slot.process().is_some()
            || slot.started_at().is_some()
            || slot.run_ref().is_some()
            || slot.runtime_reload_unconfirmed()
        {
            return Err(Failure::Frozen);
        }
        drop(slot);
        require_network(app).map_err(|_guard| Failure::Frozen)?;
        super::admission::desktop(app).map_err(|_policy| Failure::Frozen)?;
        cold::confirm_published(app, &edit).map_err(|_changed| Failure::Frozen)?;
        source
            .revalidate(&paths.profiles_dir, &|| !stopping())
            .map_err(|_source| Failure::Frozen)?;
        let _lease = store.bundled_input().map_err(|_live| Failure::Frozen)?;
        store
            .publish_ordinary(journal, transition.change, &stopping, publish)
            .map_err(|_publish| Failure::Frozen)
    })
}

/// Only the interrupted request's authenticated fallback reaches this hook.
/// Reopen the writer after the image reader has released it, then prove the
/// same operation still owns both files and the active profile setting.
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
fn reverse_activation(
    app: &AppHandle,
    expected: &Journal,
    home: &Path,
    key: &[u8; 32],
    prior: &crate::kernel::providers::recovery::Binding,
    active: &dyn Fn() -> bool,
) -> std::io::Result<()> {
    use super::super::cold::{activation, preference};
    use crate::kernel::providers::recovery::Saved;
    use std::io::ErrorKind;
    let transition = expected.active().ok_or(ErrorKind::InvalidData)?;
    if !matches!(
        expected.resume(),
        Resume::RollBack | Resume::VerifyTarget | Resume::VerifyRestore(_)
    ) || transition.fallback.is_none()
        || !active()
    {
        return Err(ErrorKind::Interrupted.into());
    }
    let store = Store::existing(home)?.ok_or(ErrorKind::NotFound)?;
    if store.read()? != *expected || store.stop_requested()? {
        return Err(ErrorKind::Interrupted.into());
    }
    store.require_retired()?;
    let target = transition.change.target;
    let edit = if zephyr_kernel_install::recovery::BundledImage::identifies(&store, key, target.id)?
    {
        use crate::core_manager::{core::core_process::get_core_exe_path, resolve_app_paths};
        use zephyr_kernel_install::recovery::{BundledImage, BundledLaunch};
        let paths = resolve_app_paths(app).map_err(|_paths| ErrorKind::NotFound)?;
        let exe = get_core_exe_path(app).map_err(|_exe| ErrorKind::NotFound)?;
        let launch = BundledLaunch::verify(&paths.core_dir, &exe, &[], active)?;
        let profile = app
            .state::<crate::SettingsState>()
            .0
            .try_lock()
            .map_err(|_lock| ErrorKind::WouldBlock)?
            .last_config
            .clone()
            .ok_or(ErrorKind::InvalidData)?;
        let image = BundledImage::open(&store, key, target.id)?;
        crate::kernel::supervisor::bundled::Binding::interrupted_edit(
            &image, &launch, target, &profile,
        )?
    } else {
        Saved::open(&store, key, target.id)?.binding().clone()
    };
    let binding = &edit;
    let projection = activation::Return::prepare(app, binding, prior, active)?;
    let lifecycle = tokio::runtime::Handle::current()
        .block_on(Lifecycle::acquire(app))
        .map_err(|_lock| ErrorKind::WouldBlock)?;
    super::admission::eligible(app, prior.elevated)
        .map_err(|_guard| ErrorKind::PermissionDenied)?;
    preference::rollback_checked(app, &lifecycle, binding, || {
        projection.confirm(app, prior)?;
        if !active() || store.stop_requested()? || store.read()? != *expected {
            return Err(ErrorKind::Interrupted.into());
        }
        store.require_retired()
    })
}

/// Only interrupted changes can restore a different profile. A stable
/// extension must continue through its own intent and retry checks.
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
fn recover_ordinary(
    app: &AppHandle,
    store: &mut Store,
    journal: &Journal,
    key: &[u8; 32],
    stopping: &dyn Fn() -> bool,
    authorized: bool,
) -> Result<Option<Status>, Failure> {
    use crate::{
        core_manager::core::session::SessionOwner,
        kernel::supervisor::{
            bundled::{Binding, Restored},
            recovery::Rollback,
            ProcessOwner, Supervisor,
        },
    };
    use zephyr_kernel::recovery::Stage;
    let transition = journal.active().ok_or(Failure::Frozen)?;
    let Some(snapshot) = transition.fallback else {
        return Ok(None);
    };
    if transition.stage == Stage::Stable
        || !zephyr_kernel_install::recovery::BundledImage::identifies(store, key, snapshot.id)
            .map_err(|_io| Failure::Frozen)?
    {
        return Ok(None);
    }
    let owner = ProcessOwner {
        operation: transition.change.operation,
        ..ProcessOwner::primary(1)
    };
    let session = owner
        .run
        .durable()
        .map_err(|_session| Failure::Frozen)?
        .session;
    if transition.change.target.run.session == session
        || matches!(transition.stage, Stage::Restoring(r) | Stage::Restored(r) if r.session == session)
    {
        return Err(Failure::Stale);
    }
    // An intact original choice needs no authority from the failed target.
    // Preserve that recovery path even if the new image is unreadable.
    let reopen = || super::super::cold::reopen(app, store, key, snapshot, &|| !stopping());
    let (standby, access) = match reopen() {
        Ok(ready) => ready,
        Err(_) if !matches!(transition.stage, Stage::Restored(_)) => {
            let target = transition.change.target;
            if zephyr_kernel_install::recovery::BundledImage::identifies(store, key, target.id)
                .map_err(|_io| Failure::Frozen)?
            {
                super::super::cold::device::recover(app, store, key, journal, stopping)
                    .map_err(|_conflict| Failure::Frozen)?
            } else {
                recover_preference(app, store, key, target, stopping)?;
                reopen().map_err(|_check| Failure::Frozen)?
            }
        }
        Err(_) => return Err(Failure::Frozen),
    };
    if standby.binding.elevated && !matches!(transition.stage, Stage::Restored(_)) {
        if let Some(status) = host_gate(journal, authorized) {
            return Ok(Some(status));
        }
    }
    #[cfg(any(windows, target_os = "macos"))]
    let standby = {
        let mut staged = standby;
        if !matches!(transition.stage, Stage::Restored(_)) {
            let root = install::root(app).map_err(|_paths| Failure::Frozen)?;
            staged
                .reserve_host(&root, owner.run.instance)
                .map_err(|_host| Failure::Frozen)?;
        }
        staged
    };
    let lifecycle = tokio::runtime::Handle::current()
        .block_on(Lifecycle::acquire(app))
        .map_err(|_lock| Failure::Frozen)?;
    let slot = app.state::<super::CoreState>();
    let allowed = |binding: &Binding| {
        super::admission::eligible(app, binding.elevated)
            .map_err(|_guard| std::io::ErrorKind::PermissionDenied)?;
        (access.authorize)(binding)
    };
    let mut host = SessionOwner::<Restored>::capture_for(&slot.0, 0, stopping, &allowed, None)
        .map_err(|_owner| Failure::Stale)?;
    let supervisor = Supervisor::installed().map_err(|_missing| Failure::Frozen)?;
    let admission = lifecycle.admit_retry(|| {
        if stopping() || store.stop_requested().map_err(|_io| Failure::Frozen)? {
            return Err(Failure::Stopped);
        }
        store.require_retired().map_err(|_io| Failure::Frozen)?;
        allowed(&standby.binding).map_err(|_denied| Failure::Frozen)?;
        if let Stage::Restored(_) = transition.stage {
            // The previous app committed a verified restore but died before
            // releasing it. Its retired process has no remaining launch claim.
            standby.confirm().map_err(|_guard| Failure::Frozen)?;
            let published = transition.current().ok_or(Failure::Frozen)?;
            store
                .update(journal, |j| j.release_restored(published))
                .map_err(|_io| Failure::Frozen)?;
            return Ok(None);
        }
        standby.admit(None).map_err(|_guard| Failure::Frozen)?;
        Rollback {
            store,
            expected: journal,
            owner,
            supervisor,
        }
        .claim(&mut host, false)
        .map(Some)
    })?;
    if let Some(claim) = admission {
        let live = claim.execute_bundled(standby, &mut host)?;
        let published = live.snapshot;
        host.publish_with(live, ())
            .map_err(|_commit| Failure::Frozen)?;
        if stopping() || store.stop_requested().map_err(|_io| Failure::Frozen)? {
            return Err(Failure::Stopped);
        }
        let restored = store.read().map_err(|_io| Failure::Frozen)?;
        store
            .update(&restored, |j| j.release_restored(published))
            .map_err(|_io| Failure::Frozen)?;
    }
    // The outer start and mode guards cover readiness, publication and
    // durable release. Only the synchronous config guard ended at admission.
    drop(lifecycle);
    Ok(Some(Status::Ordinary))
}

/// Only an interrupted transition with a bundled predecessor may undo a
/// switch. Retain the journal writer throughout, but keep decryption and
/// profile verification outside the lifecycle and synchronous file guards.
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
fn recover_preference(
    app: &AppHandle,
    store: &Store,
    key: &[u8; 32],
    target: zephyr_kernel::recovery::Snapshot,
    stopping: &dyn Fn() -> bool,
) -> Result<(), Failure> {
    use crate::kernel::providers::recovery::Saved;
    use zephyr_kernel_install::recovery::ExtensionImage;
    let image = ExtensionImage::open(store, key, target.id).map_err(|_io| Failure::Frozen)?;
    let ExtensionImage::Managed(managed) = image else {
        return Err(Failure::Frozen);
    };
    let saved = Saved::from_image(managed).map_err(|_invalid| Failure::Frozen)?;
    let binding = saved.binding();
    if binding.preference.is_none() && binding.activation.is_none() {
        return Err(Failure::Frozen);
    }
    let policy = super::super::cold::preference::recovery_source(app, binding, &|| !stopping())
        .map_err(|_source| Failure::Frozen)?;
    let lifecycle = tokio::runtime::Handle::current()
        .block_on(Lifecycle::acquire(app))
        .map_err(|_lock| Failure::Frozen)?;
    if stopping() || store.stop_requested().map_err(|_io| Failure::Frozen)? {
        return Err(Failure::Stopped);
    }
    store.require_retired().map_err(|_io| Failure::Frozen)?;
    super::super::cold::preference::rollback_checked(app, &lifecycle, binding, policy)
        .map_err(|_conflict| Failure::Frozen)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_start_requires_a_persisted_choice_and_never_releases_protection() {
        let mut settings = crate::Settings {
            tun_enabled: Some(true),
            ..crate::Settings::default()
        };
        assert_eq!(
            require_local_policy(&settings).is_err(),
            cfg!(target_os = "macos")
        );
        assert!(accept_local_policy(&mut settings, |_| Err("disk".to_owned())).is_err());
        assert_eq!(settings.tun_enabled, Some(true));
        settings.protect_during_disconnect = Some(true);
        assert!(accept_local_policy(&mut settings, |_| panic!()).is_err());
        assert_eq!(settings.tun_enabled, Some(true));
        let gate = Startup::default();
        gate.0.send_replace(Status::Ordinary);
        settings.protect_during_disconnect = None;
        gate.release_requirement(&mut settings, |_| Ok(())).unwrap();
        assert!(gate.can_enter());
        assert_eq!(settings.tun_enabled, Some(true));
        assert!(!settings.requires_system_guard());
        assert!(accept_local_policy(&mut settings, |_| Err("disk".to_owned())).is_err());
        accept_local_policy(&mut settings, |next| {
            assert_eq!(next.tun_enabled, Some(false));
            Ok(())
        })
        .unwrap();
        assert_eq!(settings.tun_enabled, Some(false));
        assert!(require_local_policy(&settings).is_ok());
        assert!(accept_local_policy(&mut settings, |_| panic!()).is_err());
    }

    #[test]
    fn disconnect_warning_accepts_only_known_locales() {
        let english = disconnect_warning("en");
        assert!(english.contains("future starts"));
        assert_eq!(disconnect_warning("zh\nOK"), english);
        assert_eq!(disconnect_warning(""), english);
        for lang in [
            "zh", "ja", "ko", "ru", "es", "fa", "tk", "my", "ar", "ur", "sw", "tr", "vi",
        ] {
            let warning = disconnect_warning(lang);
            assert_ne!(warning, english);
            assert!(warning.contains("TUN"));
            assert!(warning.contains("\n\n"));
        }
        let chinese = disconnect_warning("zh");
        assert!(chinese.contains("本机") && chinese.contains("绕过代理"));
    }

    #[test]
    fn automatic_restore_without_device_never_authorizes_a_host() {
        let mut settings = crate::Settings {
            tun_enabled: Some(false),
            protect_during_disconnect: Some(false),
            ..Default::default()
        };
        guard::restore_checked(
            false,
            || true,
            || panic!("unexpected host authorization"),
            || save_automatic(&mut settings, true, |_| Ok(())),
        )
        .unwrap();
        assert_eq!(settings.protect_during_disconnect, None);
        assert!(!settings.requires_system_guard());
        assert!(
            guard::restore_checked(false, || false, || panic!("stale"), || panic!("write"))
                .is_err()
        );
    }

    #[test]
    fn automatic_restore_requires_verified_device_and_same_generation() {
        let current = std::cell::Cell::new(true);
        assert!(guard::restore_checked(
            true,
            || current.get(),
            || Err(guard::UNAVAILABLE),
            || panic!("unverified")
        )
        .is_err());
        assert!(guard::restore_checked(
            true,
            || current.get(),
            || {
                current.set(false);
                Ok(())
            },
            || panic!("replaced")
        )
        .is_err());
        assert!(!current.get());
    }

    #[test]
    fn automatic_protection_survives_reopen_and_failed_writes_do_not_publish() {
        let gate = Startup::default();
        gate.0.send_replace(Status::Stopped);
        let mut settings = crate::Settings {
            tun_enabled: Some(true),
            ..Default::default()
        };
        gate.release_requirement(&mut settings, |_| Ok(())).unwrap();
        let reopen = |s: &crate::Settings| {
            serde_json::from_value::<crate::Settings>(serde_json::to_value(s).unwrap()).unwrap()
        };
        settings = reopen(&settings);
        assert!(!settings.requires_system_guard());
        assert!(save_automatic(&mut settings, true, |_| panic!("TUN requested")).is_err());
        assert!(save_automatic(&mut settings, false, |_| Err("io".to_owned())).is_err());
        assert_eq!(settings.protect_during_disconnect, Some(false));
        save_automatic(&mut settings, false, |_| Ok(())).unwrap();
        assert!(reopen(&settings).requires_system_guard());
        assert!(save_automatic(&mut settings, false, |_| panic!("stale")).is_err());
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    #[tokio::test]
    async fn failed_publication_freezes_both_startup_paths() {
        let gate = Startup::default();
        gate.0.send_replace(Status::Extension);
        assert!(gate.can_enter());
        assert!(gate
            .published(Err(std::io::ErrorKind::AlreadyExists.into()))
            .is_err());
        assert!(!gate.can_enter());
        assert!(!settled(gate.0.subscribe(), false).await);
        let fresh = Startup::default();
        fresh.published(Ok(())).unwrap();
        assert!(fresh.can_enter());
        assert!(settled(fresh.0.subscribe(), false).await);
    }

    #[tokio::test]
    async fn stop_during_reconciliation_prevents_automatic_start_even_without_a_journal() {
        let gate = Startup::default();
        gate.finish_reconciliation(Status::Ordinary, || true);
        assert!(!settled(gate.0.subscribe(), false).await);
        assert!(*gate.0.borrow() == Status::Stopped);
        gate.finish_reconciliation(Status::Repair, || true);
        assert!(!gate.can_enter());
    }

    #[tokio::test]
    async fn protection_retry_is_single_flight_and_respects_stop() {
        let gate = Startup::default();
        assert!(!gate.retry_protection());
        gate.0.send_replace(Status::ProtectionUnavailable);
        assert!(gate.retry_protection());
        assert!(!gate.can_enter());
        assert!(!gate.retry_protection());
        gate.finish_reconciliation(Status::Ordinary, || true);
        assert!(!settled(gate.0.subscribe(), false).await);
        assert!(!gate.retry_protection());
    }

    #[tokio::test]
    async fn unavailable_protection_blocks_both_starts_and_background_network() {
        let gate = Startup::default();
        gate.0.send_replace(Status::ProtectionUnavailable);
        assert!(!gate.can_enter());
        assert!(!settled(gate.0.subscribe(), false).await);
        let mut settings = crate::Settings {
            protect_during_disconnect: Some(true),
            ..Default::default()
        };
        let scheduler = settled(gate.0.subscribe(), true);
        tokio::pin!(scheduler);
        assert!(gate
            .release_requirement(&mut settings, |_| Err("io".to_owned()))
            .is_err());
        assert!(gate.protection_blocked());
        assert!(settings.requires_system_guard());
        tokio::select! {
            biased;
            _ = &mut scheduler => panic!("scheduler must wait for confirmed release"),
            () = std::future::ready(()) => (),
        }
        gate.release_requirement(&mut settings, |next| {
            assert_eq!(next.protect_during_disconnect, Some(false));
            Ok(())
        })
        .unwrap();
        assert_eq!(settings.protect_during_disconnect, Some(false));
        assert!(!gate.can_enter());
        assert!(gate
            .release_requirement(&mut settings, |_| panic!("duplicate write"))
            .is_err());
        tokio::select! {
            biased;
            _ = &mut scheduler => panic!("scheduler must wait for recovery"),
            () = std::future::ready(()) => (),
        }
        gate.finish_reconciliation(Status::Ordinary, || false);
        assert!(scheduler.await);
    }

    #[tokio::test]
    async fn pending_and_repair_cannot_release_an_ordinary_start() {
        let gate = Startup::default();
        let task = settled(gate.0.subscribe(), true);
        tokio::pin!(task);
        for state in [
            Status::Checking,
            Status::Repair,
            Status::HostRequired(2, [7; 16]),
        ] {
            gate.0.send_replace(state);
            assert!(!gate.can_enter());
            tokio::select! {
                biased;
                _ = &mut task => panic!("scheduler released without reconciliation"),
                () = std::future::ready(()) => (),
            }
        }
        assert!(!settled(gate.0.subscribe(), false).await);
        gate.0.send_replace(Status::Stopped);
        assert!(task.await);
        for state in [Status::Stopped, Status::Extension, Status::Ordinary] {
            gate.0.send_replace(state);
            assert_eq!(
                settled(gate.0.subscribe(), false).await,
                state == Status::Ordinary
            );
        }
        let (tx, rx) = watch::channel(Status::Checking);
        drop(tx);
        assert!(!settled(rx, false).await);
    }
}

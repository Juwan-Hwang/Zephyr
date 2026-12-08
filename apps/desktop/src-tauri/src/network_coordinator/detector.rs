//! Network state detector and Wi-Fi SSID sampling.

use std::sync::Mutex;
use std::time::Instant;

use super::types::{InterfaceType, NetworkState};

/// Network state cache TTL — avoids spawning subprocesses on every poll tick.
/// Both the SSID probe and the Ethernet probe are cached together so that a
/// single window can serve multiple callers without re-spawning
/// `netsh`, `networksetup`, `ifconfig`, or `GetAdaptersAddresses`.
///
/// Cache TTL — kept below the 5-second polling interval so polling
/// ticks always detect a fresh state rather than a potentially stale one.
const STATE_CACHE_TTL_SECS: u64 = 4;

/// Cached network state (SSID + Ethernet) with the instant it was observed.
static STATE_CACHE: Mutex<Option<(NetworkState, Instant)>> = Mutex::new(None);

/// Detect the current `WiFi` SSID with TTL caching.
#[must_use]
pub fn detect_ssid() -> Option<String> {
    // Fast path: return cached SSID if the full state is still fresh.
    if let Ok(cache) = STATE_CACHE.lock() {
        if let Some((cached, instant)) = cache.as_ref() {
            if instant.elapsed().as_secs() < STATE_CACHE_TTL_SECS {
                return cached.ssid.clone();
            }
        }
    }

    let state = detect_network_state_uncached();

    // Cache is already refreshed by detect_network_state_uncached.
    state.ssid
}

/// Explicitly invalidate the network state cache (e.g. after a network change event).
pub fn invalidate_ssid_cache() {
    if let Ok(mut cache) = STATE_CACHE.lock() {
        *cache = None;
    }
}

/// Classify the current network state based on a detected SSID.
/// Shared by both cached and uncached detection paths.
#[must_use]
fn classify_network_state(ssid: Option<String>) -> NetworkState {
    if let Some(s) = ssid {
        return NetworkState {
            interface_type: InterfaceType::Wifi,
            is_connected: true,
            ssid: Some(s),
        };
    }

    if detect_has_ethernet() {
        return NetworkState {
            interface_type: InterfaceType::Ethernet,
            is_connected: true,
            ssid: None,
        };
    }

    NetworkState {
        interface_type: InterfaceType::None,
        is_connected: false,
        ssid: None,
    }
}

/// Sample the complete current network state with TTL caching.
///
/// Returns the cached state if fresh (within `STATE_CACHE_TTL_SECS`),
/// otherwise samples ground truth and updates the cache.
#[must_use]
pub fn detect_network_state() -> NetworkState {
    // Fast path: return cached state if still fresh.
    if let Ok(cache) = STATE_CACHE.lock() {
        if let Some((cached, instant)) = cache.as_ref() {
            if instant.elapsed().as_secs() < STATE_CACHE_TTL_SECS {
                return cached.clone();
            }
        }
    }

    detect_network_state_uncached()
}

/// Sample the ground-truth network state without using any cached value.
///
/// Directly queries OS interfaces (SSID + Ethernet), then updates the
/// cache with the fresh ground truth. Used by the Coordinator on debounce
/// expiration and as the fallback for cache-miss in `detect_network_state`.
#[must_use]
pub fn detect_network_state_uncached() -> NetworkState {
    let state = classify_network_state(detect_ssid_uncached());

    // Refresh cache with the newly sampled ground truth
    if let Ok(mut cache) = STATE_CACHE.lock() {
        *cache = Some((state.clone(), Instant::now()));
    }

    state
}

/// Platform-specific SSID detection without caching (Windows).
///
/// Uses Windows Native Wi-Fi API (`wlanapi.dll`, loaded dynamically from
/// `System32` via `LoadLibraryExW`) instead of spawning `netsh.exe`.
/// Avoiding subprocess creation eliminates:
/// - `netsh.exe - Application Error (0xc0000142)` dialogs during Windows
///   shutdown/sign-out while the desktop session is tearing down;
/// - 5-second subprocess timeouts under memory/CPU pressure;
/// - locale-dependent text parsing.
#[cfg(target_os = "windows")]
#[must_use]
pub fn detect_ssid_uncached() -> Option<String> {
    win_wlan::detect_connected_ssid()
}

#[cfg(target_os = "windows")]
mod win_wlan {
    use std::ffi::c_void;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    use windows_sys::core::{BOOL, GUID};
    use windows_sys::Win32::Foundation::{FreeLibrary, HANDLE, HMODULE};
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
    };

    const WLAN_API_VERSION_2: u32 = 2;
    const WLAN_INTERFACE_STATE_CONNECTED: i32 = 1;
    const WLAN_INTF_OPCODE_CURRENT_CONNECTION: i32 = 7;
    /// Throttle retries after a failed `wlanapi.dll` load so transient OS failures
    /// can recover without repeatedly probing a genuinely absent DLL every 5 s.
    const WLAN_LOAD_RETRY_INTERVAL: Duration = Duration::from_secs(60);

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub(super) struct Dot11Ssid {
        pub u_ssid_length: u32,
        pub uc_ssid: [u8; 32],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub(super) struct WlanInterfaceInfo {
        pub interface_guid: GUID,
        pub str_interface_description: [u16; 256],
        pub is_state: i32,
    }

    #[repr(C)]
    pub(super) struct WlanInterfaceInfoList {
        pub dw_number_of_items: u32,
        pub dw_index: u32,
        pub interface_info: [WlanInterfaceInfo; 1],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub(super) struct WlanAssociationAttributes {
        pub dot11_ssid: Dot11Ssid,
        pub dot11_bss_type: i32,
        pub dot11_bssid: [u8; 6],
        pub dot11_phy_type: i32,
        pub u_dot11_phy_index: u32,
        pub wlan_signal_quality: u32,
        pub ul_rx_rate: u32,
        pub ul_tx_rate: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub(super) struct WlanSecurityAttributes {
        pub b_security_enabled: BOOL,
        pub b_one_x_enabled: BOOL,
        pub dot11_auth_algorithm: i32,
        pub dot11_cipher_algorithm: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub(super) struct WlanConnectionAttributes {
        pub is_state: i32,
        pub wlan_connection_mode: i32,
        pub str_profile_name: [u16; 256],
        pub wlan_association_attributes: WlanAssociationAttributes,
        pub wlan_security_attributes: WlanSecurityAttributes,
    }

    type WlanOpenHandleFn =
        unsafe extern "system" fn(u32, *const c_void, *mut u32, *mut HANDLE) -> u32;
    type WlanCloseHandleFn = unsafe extern "system" fn(HANDLE, *const c_void) -> u32;
    type WlanEnumInterfacesFn =
        unsafe extern "system" fn(HANDLE, *const c_void, *mut *mut WlanInterfaceInfoList) -> u32;
    type WlanQueryInterfaceFn = unsafe extern "system" fn(
        HANDLE,
        *const GUID,
        i32,
        *const c_void,
        *mut u32,
        *mut *mut c_void,
        *mut i32,
    ) -> u32;
    type WlanFreeMemoryFn = unsafe extern "system" fn(*const c_void);

    #[derive(Clone, Copy)]
    struct WlanApi {
        open_handle: WlanOpenHandleFn,
        close_handle: WlanCloseHandleFn,
        enum_interfaces: WlanEnumInterfacesFn,
        query_interface: WlanQueryInterfaceFn,
        free_memory: WlanFreeMemoryFn,
    }

    struct WlanClientHandle {
        handle: HANDLE,
        close_handle: WlanCloseHandleFn,
    }

    impl Drop for WlanClientHandle {
        fn drop(&mut self) {
            // SAFETY: `self.handle` was returned by `WlanOpenHandle` and is closed once here.
            let _ = unsafe { (self.close_handle)(self.handle, std::ptr::null()) };
        }
    }

    struct WlanMemory<T> {
        ptr: *mut T,
        free_memory: WlanFreeMemoryFn,
    }

    impl<T> Drop for WlanMemory<T> {
        fn drop(&mut self) {
            if !self.ptr.is_null() {
                // SAFETY: `self.ptr` was allocated by `wlanapi.dll` (`WlanEnumInterfaces` or
                // `WlanQueryInterface`) and is freed exactly once here via `WlanFreeMemory`.
                unsafe { (self.free_memory)(self.ptr.cast::<c_void>()) };
            }
        }
    }

    enum WlanApiCache {
        Unloaded,
        Loaded(WlanApi),
        FailedAt(Instant),
    }

    fn should_attempt_wlan_load(
        last_failed_at: Option<Instant>,
        now: Instant,
        retry_interval: Duration,
    ) -> bool {
        last_failed_at.is_none_or(|prev| now.saturating_duration_since(prev) >= retry_interval)
    }

    fn try_load_wlan_api_uncached() -> Option<(WlanApi, HMODULE)> {
        // UTF-16 NUL-terminated "wlanapi.dll". Loaded dynamically from System32 so
        // Windows SKUs without Wireless LAN Service never fail at process startup.
        const WLANAPI_DLL: &[u16] = &[
            b'w' as u16,
            b'l' as u16,
            b'a' as u16,
            b'n' as u16,
            b'a' as u16,
            b'p' as u16,
            b'i' as u16,
            b'.' as u16,
            b'd' as u16,
            b'l' as u16,
            b'l' as u16,
            0,
        ];
        // SAFETY: `WLANAPI_DLL` is NUL-terminated UTF-16; `LOAD_LIBRARY_SEARCH_SYSTEM32`
        // restricts resolution strictly to System32 to prevent DLL hijacking.
        let module = unsafe {
            LoadLibraryExW(
                WLANAPI_DLL.as_ptr(),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        };
        if module.is_null() {
            return None;
        }

        let resolved = (|| {
            // SAFETY: `module` is a valid loaded handle to `wlanapi.dll` and the symbol name is NUL-terminated.
            let open_raw = unsafe { GetProcAddress(module, c"WlanOpenHandle".as_ptr().cast()) }?;
            // SAFETY: `module` is a valid loaded handle to `wlanapi.dll` and the symbol name is NUL-terminated.
            let close_raw = unsafe { GetProcAddress(module, c"WlanCloseHandle".as_ptr().cast()) }?;
            // SAFETY: `module` is a valid loaded handle to `wlanapi.dll` and the symbol name is NUL-terminated.
            let enum_raw =
                unsafe { GetProcAddress(module, c"WlanEnumInterfaces".as_ptr().cast()) }?;
            // SAFETY: `module` is a valid loaded handle to `wlanapi.dll` and the symbol name is NUL-terminated.
            let query_raw =
                unsafe { GetProcAddress(module, c"WlanQueryInterface".as_ptr().cast()) }?;
            // SAFETY: `module` is a valid loaded handle to `wlanapi.dll` and the symbol name is NUL-terminated.
            let free_raw = unsafe { GetProcAddress(module, c"WlanFreeMemory".as_ptr().cast()) }?;

            // SAFETY: Each exported symbol matches the documented Windows Native Wi-Fi ABI signature.
            let open_handle: WlanOpenHandleFn = unsafe { std::mem::transmute(open_raw) };
            // SAFETY: Each exported symbol matches the documented Windows Native Wi-Fi ABI signature.
            let close_handle: WlanCloseHandleFn = unsafe { std::mem::transmute(close_raw) };
            // SAFETY: Each exported symbol matches the documented Windows Native Wi-Fi ABI signature.
            let enum_interfaces: WlanEnumInterfacesFn = unsafe { std::mem::transmute(enum_raw) };
            // SAFETY: Each exported symbol matches the documented Windows Native Wi-Fi ABI signature.
            let query_interface: WlanQueryInterfaceFn = unsafe { std::mem::transmute(query_raw) };
            // SAFETY: Each exported symbol matches the documented Windows Native Wi-Fi ABI signature.
            let free_memory: WlanFreeMemoryFn = unsafe { std::mem::transmute(free_raw) };

            Some((
                WlanApi {
                    open_handle,
                    close_handle,
                    enum_interfaces,
                    query_interface,
                    free_memory,
                },
                module,
            ))
        })();

        if resolved.is_none() {
            // Release the module reference when symbol resolution fails so retries do not leak handles.
            // SAFETY: `module` was returned by `LoadLibraryExW` above and is not cached on failure.
            let _ = unsafe { FreeLibrary(module) };
        }
        resolved
    }

    fn load_wlan_api() -> Option<WlanApi> {
        static API_CACHE: Mutex<WlanApiCache> = Mutex::new(WlanApiCache::Unloaded);

        let now = Instant::now();
        {
            let guard = API_CACHE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match *guard {
                WlanApiCache::Loaded(api) => return Some(api),
                WlanApiCache::FailedAt(prev)
                    if !should_attempt_wlan_load(Some(prev), now, WLAN_LOAD_RETRY_INTERVAL) =>
                {
                    return None;
                }
                WlanApiCache::Unloaded | WlanApiCache::FailedAt(_) => {}
            }
        }

        let loaded = try_load_wlan_api_uncached();
        let failed_at = Instant::now();
        let (result, redundant_module) = {
            let mut guard = API_CACHE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let outcome = match *guard {
                WlanApiCache::Loaded(existing) => {
                    (Some(existing), loaded.map(|(_, module)| module))
                }
                WlanApiCache::Unloaded | WlanApiCache::FailedAt(_) => {
                    if let Some((api, _module)) = loaded {
                        *guard = WlanApiCache::Loaded(api);
                        (Some(api), None)
                    } else {
                        let latest_failure = match *guard {
                            WlanApiCache::FailedAt(prev) => prev.max(failed_at),
                            WlanApiCache::Unloaded | WlanApiCache::Loaded(_) => failed_at,
                        };
                        *guard = WlanApiCache::FailedAt(latest_failure);
                        (None, None)
                    }
                }
            };
            drop(guard);
            outcome
        };
        if let Some(module) = redundant_module {
            // Another thread won the initialization race; release our extra DLL refcount.
            // SAFETY: `module` was returned by `LoadLibraryExW` in this call and not stored.
            let _ = unsafe { FreeLibrary(module) };
        }
        result
    }

    pub(super) fn decode_dot11_ssid(ssid_length: u32, raw_ssid: &[u8; 32]) -> Option<String> {
        let len = usize::try_from(ssid_length).ok()?.min(raw_ssid.len());
        if len == 0 {
            return None;
        }
        let bytes = raw_ssid.get(..len)?;
        let decoded = String::from_utf8_lossy(bytes);
        let trimmed = decoded.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    }

    pub(super) fn detect_connected_ssid() -> Option<String> {
        let api = load_wlan_api()?;

        let mut negotiated_version: u32 = 0;
        let mut raw_handle: HANDLE = std::ptr::null_mut();
        // SAFETY: Output pointers point to initialized stack variables.
        let open_status = unsafe {
            (api.open_handle)(
                WLAN_API_VERSION_2,
                std::ptr::null(),
                &mut negotiated_version,
                &mut raw_handle,
            )
        };
        if open_status != 0 || raw_handle.is_null() {
            return None;
        }
        let client = WlanClientHandle {
            handle: raw_handle,
            close_handle: api.close_handle,
        };

        let mut list_ptr: *mut WlanInterfaceInfoList = std::ptr::null_mut();
        // SAFETY: `client.handle` is a valid open WLAN client handle; `list_ptr` receives
        // an API-owned allocation freed on drop via `WlanMemory`.
        let enum_status =
            unsafe { (api.enum_interfaces)(client.handle, std::ptr::null(), &mut list_ptr) };
        if enum_status != 0 || list_ptr.is_null() {
            return None;
        }
        let list = WlanMemory {
            ptr: list_ptr,
            free_memory: api.free_memory,
        };

        // SAFETY: `list.ptr` is non-null and initialized by `WlanEnumInterfaces`.
        let item_count = usize::try_from(unsafe { (*list.ptr).dw_number_of_items }).ok()?;
        // SAFETY: `WlanEnumInterfaces` lays out `item_count` contiguous `WlanInterfaceInfo`
        // entries starting at `interface_info`. Use `addr_of!` to avoid creating a 1-element
        // slice reference over the flexible array member.
        let items_base: *const WlanInterfaceInfo =
            unsafe { std::ptr::addr_of!((*list.ptr).interface_info) }.cast::<WlanInterfaceInfo>();

        for idx in 0..item_count {
            // SAFETY: `idx < item_count`, so `items_base.add(idx)` points to a valid
            // `WlanInterfaceInfo` entry inside the `WlanEnumInterfaces` allocation.
            let entry_ptr = unsafe { items_base.add(idx) };
            // SAFETY: `entry_ptr` points to an initialized `WlanInterfaceInfo` entry.
            let iface = unsafe { *entry_ptr };
            if iface.is_state != WLAN_INTERFACE_STATE_CONNECTED {
                continue;
            }
            if let Some(ssid) = query_interface_ssid(api, client.handle, &iface.interface_guid) {
                return Some(ssid);
            }
        }
        None
    }

    fn query_interface_ssid(api: WlanApi, handle: HANDLE, guid: &GUID) -> Option<String> {
        let mut data_size: u32 = 0;
        let mut raw_data: *mut c_void = std::ptr::null_mut();
        let mut value_type: i32 = 0;
        // SAFETY: `handle` is open, `guid` references a valid `GUID`, and output pointers
        // refer to initialized stack variables. Any returned buffer is wrapped in `WlanMemory`.
        let status = unsafe {
            (api.query_interface)(
                handle,
                guid,
                WLAN_INTF_OPCODE_CURRENT_CONNECTION,
                std::ptr::null(),
                &mut data_size,
                &mut raw_data,
                &mut value_type,
            )
        };
        if status != 0 || raw_data.is_null() {
            return None;
        }
        let data = WlanMemory {
            ptr: raw_data,
            free_memory: api.free_memory,
        };
        let actual_size = usize::try_from(data_size).ok()?;
        if actual_size < std::mem::size_of::<WlanConnectionAttributes>() {
            return None;
        }
        // SAFETY: `WlanQueryInterface(wlan_intf_opcode_current_connection)` returned a
        // buffer of at least `size_of::<WlanConnectionAttributes>()` bytes allocated by
        // `wlanapi.dll`; `read_unaligned` is safe regardless of allocator alignment.
        let attrs = unsafe { data.ptr.cast::<WlanConnectionAttributes>().read_unaligned() };
        if attrs.is_state != WLAN_INTERFACE_STATE_CONNECTED {
            return None;
        }
        decode_dot11_ssid(
            attrs.wlan_association_attributes.dot11_ssid.u_ssid_length,
            &attrs.wlan_association_attributes.dot11_ssid.uc_ssid,
        )
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn wlan_ffi_struct_sizes_match_windows_sdk() {
            assert_eq!(std::mem::size_of::<Dot11Ssid>(), 36);
            assert_eq!(std::mem::size_of::<WlanInterfaceInfo>(), 532);
            assert_eq!(std::mem::size_of::<WlanAssociationAttributes>(), 68);
            assert_eq!(std::mem::size_of::<WlanSecurityAttributes>(), 16);
            assert_eq!(std::mem::size_of::<WlanConnectionAttributes>(), 604);
        }

        #[test]
        fn decode_dot11_ssid_handles_ascii_utf8_whitespace_and_bounds() {
            let mut raw = [0u8; 32];
            raw[..8].copy_from_slice(b"Office5G");
            assert_eq!(decode_dot11_ssid(8, &raw), Some("Office5G".to_owned()));

            let zh = "咖啡馆WiFi".as_bytes();
            let mut zh_raw = [0u8; 32];
            zh_raw[..zh.len()].copy_from_slice(zh);
            assert_eq!(
                decode_dot11_ssid(u32::try_from(zh.len()).unwrap(), &zh_raw),
                Some("咖啡馆WiFi".to_owned())
            );

            assert_eq!(decode_dot11_ssid(0, &raw), None);

            let spaces = [b' '; 32];
            assert_eq!(decode_dot11_ssid(5, &spaces), None);

            // Oversized length must be clamped to 32 without panicking.
            let full = [b'A'; 32];
            assert_eq!(decode_dot11_ssid(99, &full), Some("A".repeat(32)));

            // Invalid UTF-8 bytes are decoded lossily without panicking.
            let mut invalid = [0u8; 32];
            invalid[..4].copy_from_slice(&[b'W', 0xFF, b'F', b'i']);
            assert!(decode_dot11_ssid(4, &invalid).is_some());
        }

        #[test]
        fn detect_connected_ssid_smoke_does_not_panic() {
            if let Some(ssid) = detect_connected_ssid() {
                assert!(!ssid.trim().is_empty());
                assert!(ssid.len() <= 32 * 4);
            }
        }

        #[test]
        fn wlan_load_retry_throttle_respects_interval() {
            let t0 = Instant::now();
            assert!(should_attempt_wlan_load(None, t0, WLAN_LOAD_RETRY_INTERVAL));
            assert!(!should_attempt_wlan_load(
                Some(t0),
                t0 + Duration::from_secs(30),
                WLAN_LOAD_RETRY_INTERVAL
            ));
            assert!(should_attempt_wlan_load(
                Some(t0),
                t0 + WLAN_LOAD_RETRY_INTERVAL,
                WLAN_LOAD_RETRY_INTERVAL
            ));
        }
    }
}

/// Platform-specific SSID detection without caching (macOS).
#[cfg(target_os = "macos")]
#[must_use]
pub fn detect_ssid_uncached() -> Option<String> {
    let iface = detect_macos_wifi_iface().unwrap_or_else(|| "en0".to_string());
    let output = std::process::Command::new("networksetup")
        .args(["-getairportnetwork", &iface])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout)
        .strip_prefix("Current Wi-Fi Network: ")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

/// Find the macOS Wi-Fi interface via `networksetup -listallhardwareports`.
#[cfg(target_os = "macos")]
fn detect_macos_wifi_iface() -> Option<String> {
    let output = std::process::Command::new("networksetup")
        .args(["-listallhardwareports"])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let mut found_wifi = false;
    for line in text.lines().map(str::trim) {
        if found_wifi {
            if let Some(dev) = line.strip_prefix("Device: ") {
                return Some(dev.trim().to_owned());
            }
        }
        if line.starts_with("Hardware Port:") && line.contains("Wi-Fi") {
            found_wifi = true;
        }
    }
    None
}

/// Platform-specific SSID detection without caching (Linux).
#[cfg(target_os = "linux")]
#[must_use]
pub fn detect_ssid_uncached() -> Option<String> {
    if let Ok(output) = std::process::Command::new("nmcli")
        .args(["-t", "-e", "no", "-f", "active,ssid", "dev", "wifi"])
        .output()
    {
        if output.status.success() {
            for line in String::from_utf8_lossy(&output.stdout).lines() {
                // nmcli -t terse format: "active:ssid"
                // split_once splits at the FIRST colon only, preserving
                // any colons inside the SSID (e.g. "Corp:Guest").
                let (active, ssid) = line.split_once(':').unwrap_or((line, ""));
                if active.trim() == "yes" {
                    let ssid_trimmed = ssid.trim();
                    if !ssid_trimmed.is_empty() {
                        return Some(ssid_trimmed.to_owned());
                    }
                }
            }
        }
    }

    if let Ok(output) = std::process::Command::new("iwconfig").output() {
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        for line in combined.lines() {
            if let Some(rest) = line.split("ESSID:").nth(1) {
                let trimmed = rest.trim();
                if let Some(stripped) = trimmed.strip_prefix('"') {
                    if let Some(end) = stripped.find('"') {
                        if let Some(ssid) = stripped.get(..end) {
                            if !ssid.is_empty() {
                                return Some(ssid.to_owned());
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

/// Platform-specific SSID detection without caching (fallback).
#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
#[must_use]
pub fn detect_ssid_uncached() -> Option<String> {
    None
}

/// Check if an Ethernet connection is active (Windows).
///
/// Uses `GetAdaptersAddresses` Win32 API instead of `netsh` text parsing,
/// because `netsh` localizes the interface Name column (e.g. "以太网", "イーサネット")
/// while the State column stays English.  Relying on Name matching would miss
/// locales we haven't enumerated.  The API returns structured `IfType` and
/// `OperStatus` enum values that are locale-invariant.
#[cfg(target_os = "windows")]
fn detect_has_ethernet() -> bool {
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
        GAA_FLAG_SKIP_MULTICAST, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows_sys::Win32::NetworkManagement::Ndis::{IfOperStatusUp, IF_OPER_STATUS};

    // AF_UNSPEC = 0 (query both IPv4 and IPv6 adapters)
    const AF_UNSPEC: u32 = 0;
    const IF_TYPE_ETHERNET_CSMACD: u32 = 6;

    // Start with a reasonable buffer; grow if needed (ERROR_BUFFER_OVERFLOW = 111).
    let mut size: u32 = 8192;
    let mut attempts = 0;
    while attempts < 3 {
        // Allocate a properly aligned buffer: IP_ADAPTER_ADDRESSES_LH is a
        // repr(C) struct that requires pointer alignment on 64-bit systems.
        // Vec<u8> only guarantees 1-byte alignment, so casting it to a struct
        // pointer would be undefined behavior.
        let layout = match std::alloc::Layout::from_size_align(
            size as usize,
            std::mem::align_of::<IP_ADAPTER_ADDRESSES_LH>(),
        ) {
            Ok(l) => l,
            Err(_) => return false,
        };
        // SAFETY: `layout.size() > 0` (size starts at 8192), so the allocation
        // is valid. The pointer is valid for the duration of this loop iteration.
        let ptr = unsafe { std::alloc::alloc(layout) };
        if ptr.is_null() {
            // Allocation failure in a best-effort detection helper —
            // return false rather than aborting the entire process.
            return false;
        }
        // sizepointer is InOut: must hold the buffer size on input,
        // receives the required size on output.
        let mut ret: u32 = size;
        // SAFETY: GetAdaptersAddresses is a thread-safe Win32 API. The buffer is
        // valid for the duration of the call. If it returns ERROR_BUFFER_OVERFLOW,
        // the output is partial but `ret` holds the required size.
        let result = unsafe {
            GetAdaptersAddresses(
                AF_UNSPEC,
                GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER,
                std::ptr::null(),
                ptr as *mut IP_ADAPTER_ADDRESSES_LH,
                &mut ret,
            )
        };
        match result {
            0 => {
                // Success — walk the linked list of adapters.
                let mut current = ptr as *const IP_ADAPTER_ADDRESSES_LH;
                while !current.is_null() {
                    // SAFETY: `current` points into the buffer returned by
                    // GetAdaptersAddresses on success. The linked list stays valid
                    // for the lifetime of the buffer.
                    let adapter = unsafe { &*current };
                    if adapter.IfType == IF_TYPE_ETHERNET_CSMACD
                        && adapter.OperStatus == IfOperStatusUp as IF_OPER_STATUS
                    {
                        // SAFETY: deallocate the buffer before returning.
                        unsafe { std::alloc::dealloc(ptr, layout) };
                        return true;
                    }
                    current = adapter.Next;
                }
                // SAFETY: deallocate the buffer before returning.
                unsafe { std::alloc::dealloc(ptr, layout) };
                return false;
            }
            111 => {
                // ERROR_BUFFER_OVERFLOW — reallocate with returned size.
                // SAFETY: deallocate the old buffer before growing.
                unsafe { std::alloc::dealloc(ptr, layout) };
                size = ret.max(size.saturating_mul(2));
            }
            _ => {
                // SAFETY: deallocate the buffer before returning.
                unsafe { std::alloc::dealloc(ptr, layout) };
                return false;
            }
        }
        attempts += 1;
    }
    false
}

/// Check if an Ethernet connection is active (macOS).
#[cfg(target_os = "macos")]
fn detect_has_ethernet() -> bool {
    if let Ok(output) = std::process::Command::new("ifconfig").output() {
        if output.status.success() {
            let text = String::from_utf8_lossy(&output.stdout);
            let wifi_iface = detect_macos_wifi_iface().unwrap_or_else(|| "en0".to_owned());
            let mut current: Option<String> = None;
            for line in text.lines() {
                if !line.starts_with(char::is_whitespace) {
                    current = line.split(':').next().map(str::to_owned);
                } else if line.contains("status: active") {
                    if let Some(name) = current.as_deref() {
                        if name.starts_with("en") && name != wifi_iface {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

/// Check if an Ethernet connection is active (Linux).
#[cfg(target_os = "linux")]
fn detect_has_ethernet() -> bool {
    if let Ok(entries) = std::fs::read_dir("/sys/class/net") {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if (name.starts_with("eth") || name.starts_with("en"))
                && !entry.path().join("wireless").exists()
            {
                let operstate = entry.path().join("operstate");
                if let Ok(content) = std::fs::read_to_string(operstate) {
                    if content.trim() == "up" {
                        return true;
                    }
                    if content.trim() == "unknown"
                        && std::fs::read_to_string(entry.path().join("carrier"))
                            .is_ok_and(|c| c.trim() == "1")
                    {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Check if an Ethernet connection is active (fallback).
#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
fn detect_has_ethernet() -> bool {
    false
}

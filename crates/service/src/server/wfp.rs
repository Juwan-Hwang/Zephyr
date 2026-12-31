//! Persistent filters, never tied to the pipe's lifetime. A replacement is
//! visible to BFE only as a complete transaction, including both families.
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    ptr,
    sync::Mutex,
};
use windows_sys::{
    core::GUID,
    Win32::{
        Foundation::{FWP_E_FILTER_NOT_FOUND, FWP_E_SUBLAYER_NOT_FOUND, HANDLE},
        NetworkManagement::{
            IpHelper::{FreeMibTable, GetIfTable2, IF_TYPE_PROP_VIRTUAL, IF_TYPE_TUNNEL},
            WindowsFilteringPlatform as w,
        },
        System::Rpc::RPC_C_AUTHN_WINNT,
    },
};
use zephyr_service::{
    layout::is_sid_string,
    protocol::{ErrorCode, GuardAction},
    win::wide,
};

type Result<T> = std::result::Result<T, ErrorCode>;
const BASE: u128 = 0x2dbe5003_9060_482b_a921_28ec91676a00;
const SUB: GUID = GUID::from_u128(BASE);
const LAYERS: [GUID; 4] = [
    w::FWPM_LAYER_ALE_AUTH_CONNECT_V4,
    w::FWPM_LAYER_ALE_AUTH_CONNECT_V6,
    w::FWPM_LAYER_ALE_AUTH_RECV_ACCEPT_V4,
    w::FWPM_LAYER_ALE_AUTH_RECV_ACCEPT_V6,
];
static LOCK: Mutex<()> = Mutex::new(());
const OWNER: &[u8] = b"zephyr:disconnect:v11";
type Filters = Vec<Option<u64>>;
struct Installation {
    filters: Filters,
    program: Option<PathBuf>,
}
static EXPECTED: Mutex<Installation> = Mutex::new(Installation {
    filters: Vec::new(),
    program: None,
});

// WFP persists across service restarts. The SID belongs in the same
// transaction as the block, not in process memory or a client setting.
enum Caller<'a> {
    Account(&'a str),
    Uninstall,
}

impl Caller<'_> {
    fn marker(&self) -> Result<Vec<u8>> {
        let Self::Account(sid) = self else {
            return Err(ErrorCode::PolicyDenied);
        };
        if !is_sid_string(sid) {
            return Err(ErrorCode::NotAuthorized);
        }
        Ok([OWNER, b":", sid.as_bytes()].concat())
    }

    fn authorize(&self, marker: &[u8]) -> Result<()> {
        // Only the elevated uninstall path may remove an older unbound block.
        if marker == OWNER && matches!(self, Self::Uninstall) {
            return Ok(());
        }
        let sid = marker
            .strip_prefix(OWNER)
            .and_then(|tail| tail.strip_prefix(b":"))
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .filter(|value| is_sid_string(value))
            .ok_or(ErrorCode::PolicyDenied)?;
        if matches!(self, Self::Account(caller) if *caller != sid) {
            return Err(ErrorCode::Occupied);
        }
        Ok(())
    }
}

fn check(code: u32) -> Result<()> {
    (code == 0).then_some(()).ok_or(ErrorCode::Internal)
}

struct Engine<'a>(HANDLE, Caller<'a>);
impl Drop for Engine<'_> {
    fn drop(&mut self) {
        // SAFETY: unique live engine, closing aborts any incomplete transaction.
        unsafe { w::FwpmEngineClose0(self.0) };
    }
}

struct Allocation<T>(*mut T);
impl<T> Allocation<T> {
    const fn checked(raw: *mut T) -> Result<Self> {
        if raw.is_null() {
            return Err(ErrorCode::Internal);
        }
        Ok(Self(raw))
    }
}

impl<T> Drop for Allocation<T> {
    fn drop(&mut self) {
        // SAFETY: all instances own a successful WFP allocation.
        unsafe { w::FwpmFreeMemory0(ptr::from_mut(&mut self.0).cast()) };
    }
}

fn key(family: usize, slot: u8) -> GUID {
    GUID::from_u128(BASE + 1 + (family as u128) * 4 + u128::from(slot))
}

fn same(a: GUID, b: GUID) -> bool {
    (a.data1, a.data2, a.data3, a.data4) == (b.data1, b.data2, b.data3, b.data4)
}

fn interface_field(layer: GUID) -> GUID {
    if same(layer, w::FWPM_LAYER_ALE_AUTH_RECV_ACCEPT_V4)
        || same(layer, w::FWPM_LAYER_ALE_AUTH_RECV_ACCEPT_V6)
    {
        w::FWPM_CONDITION_IP_LOCAL_INTERFACE
    } else {
        w::FWPM_CONDITION_IP_NEXTHOP_INTERFACE
    }
}

impl<'a> Engine<'a> {
    fn open(caller: Caller<'a>) -> Result<Self> {
        let mut engine = ptr::null_mut();
        // SAFETY: local engine, current service credentials, writable handle.
        check(unsafe {
            w::FwpmEngineOpen0(
                ptr::null(),
                RPC_C_AUTHN_WINNT,
                ptr::null(),
                ptr::null(),
                &mut engine,
            )
        })?;
        Ok(Self(engine, caller))
    }

    fn owns_sublayer(&self) -> Result<bool> {
        let mut raw = ptr::null_mut();
        // SAFETY: fixed sublayer key and writable output pointer.
        let code = unsafe { w::FwpmSubLayerGetByKey0(self.0, &SUB, &mut raw) };
        if code == FWP_E_SUBLAYER_NOT_FOUND.cast_unsigned() {
            return Ok(false);
        }
        check(code)?;
        let owned = Allocation::checked(raw)?;
        // SAFETY: the successful lookup owns the record and its provider blob.
        let sub = unsafe { &*owned.0 };
        let data = &sub.providerData;
        if sub.flags != w::FWPM_SUBLAYER_FLAG_PERSISTENT
            || sub.weight != u16::MAX
            || !(OWNER.len()..=256).contains(&(data.size as usize))
            || data.data.is_null()
        {
            return Err(ErrorCode::PolicyDenied);
        }
        // SAFETY: the OS owns the non-null blob of the checked size until drop.
        let marker = unsafe { std::slice::from_raw_parts(data.data, data.size as usize) };
        self.1.authorize(marker)?;
        Ok(true)
    }

    fn lookup(&self, family: usize, slot: u8, layer: GUID) -> Result<Option<u64>> {
        let mut filter = ptr::null_mut();
        // SAFETY: fixed key and writable output pointer.
        let code = unsafe { w::FwpmFilterGetByKey0(self.0, &key(family, slot), &mut filter) };
        if code == FWP_E_FILTER_NOT_FOUND.cast_unsigned() {
            return Ok(None);
        }
        check(code)?;
        let owned = Allocation::checked(filter)?;
        // SAFETY: successful lookup owns this record until `owned` drops.
        let f = unsafe { &*owned.0 };
        if !same(f.subLayerKey, SUB)
            || !same(f.layerKey, layer)
            || f.flags & w::FWPM_FILTER_FLAG_PERSISTENT == 0
            || f.flags & w::FWPM_FILTER_FLAG_DISABLED != 0
            || f.action.r#type
                != if slot == 0 {
                    w::FWP_ACTION_BLOCK
                } else {
                    w::FWP_ACTION_PERMIT
                }
            || f.numFilterConditions != u32::from(slot != 0)
        {
            return Err(ErrorCode::PolicyDenied);
        }
        if slot != 0 {
            // SAFETY: WFP returned exactly one owned condition above.
            let condition = unsafe { f.filterCondition.as_ref() }.ok_or(ErrorCode::PolicyDenied)?;
            let value = &condition.conditionValue;
            let valid = match slot {
                1 => {
                    same(condition.fieldKey, w::FWPM_CONDITION_FLAGS)
                    && condition.matchType == w::FWP_MATCH_FLAGS_ALL_SET
                    && value.r#type == w::FWP_UINT32
                    // SAFETY: the discriminant above selects uint32.
                    && unsafe { value.Anonymous.uint32 } == w::FWP_CONDITION_FLAG_IS_LOOPBACK
                }
                2 => {
                    same(condition.fieldKey, w::FWPM_CONDITION_ALE_APP_ID)
                        && condition.matchType == w::FWP_MATCH_EQUAL
                        && value.r#type == w::FWP_BYTE_BLOB_TYPE
                }
                3 => {
                    same(condition.fieldKey, interface_field(layer))
                        && condition.matchType == w::FWP_MATCH_EQUAL
                        && value.r#type == w::FWP_UINT64
                }
                _ => false,
            };
            if !valid {
                return Err(ErrorCode::PolicyDenied);
            }
        }
        Ok(Some(f.filterId))
    }

    fn readback(&self) -> Result<Filters> {
        let mut filters = Filters::new();
        for (family, layer) in LAYERS.into_iter().enumerate() {
            for slot in 0..4 {
                filters.push(self.lookup(family, slot, layer)?);
            }
        }
        Ok(filters)
    }

    fn verify(&self) -> Result<bool> {
        if !self.owns_sublayer()? {
            return Err(ErrorCode::PolicyDenied);
        }
        let observed = self.readback()?;
        let expected = EXPECTED.lock().map_err(|_lock| ErrorCode::Internal)?;
        let verified = matches_installation(&expected.filters, &observed);
        drop(expected);
        if !verified {
            return Err(ErrorCode::PolicyDenied);
        }
        Ok(true)
    }

    fn armed(&self) -> Result<bool> {
        let mut count = 0_usize;
        for (family, layer) in LAYERS.into_iter().enumerate() {
            for slot in 0..2 {
                count += usize::from(self.lookup(family, slot, layer)?.is_some());
            }
        }
        match count {
            0 => Ok(false),
            n if n == 2 * LAYERS.len() => Ok(true),
            _ => Err(ErrorCode::PolicyDenied),
        }
    }

    fn add(
        &self,
        family: usize,
        layer: GUID,
        slot: u8,
        condition: Option<&mut w::FWPM_FILTER_CONDITION0>,
    ) -> Result<u64> {
        let mut name = wide("Zephyr TUN");
        let mut f = w::FWPM_FILTER0 {
            filterKey: key(family, slot),
            layerKey: layer,
            subLayerKey: SUB,
            flags: w::FWPM_FILTER_FLAG_PERSISTENT,
            ..Default::default()
        };
        f.displayData.name = name.as_mut_ptr();
        f.weight.r#type = w::FWP_UINT8;
        f.weight.Anonymous.uint8 = slot;
        f.action.r#type = w::FWP_ACTION_BLOCK;
        if let Some(test) = condition {
            f.action.r#type = w::FWP_ACTION_PERMIT;
            f.numFilterConditions = 1;
            f.filterCondition = test;
        }
        let mut id = 0;
        // SAFETY: WFP copies the filter and condition, writing its unique ID.
        check(unsafe { w::FwpmFilterAdd0(self.0, &f, ptr::null_mut(), &mut id) })?;
        Ok(id)
    }

    fn rules(
        &self,
        family: usize,
        layer: GUID,
        program: Option<&Path>,
        device: Option<u64>,
    ) -> Result<[Option<u64>; 4]> {
        let block = self.add(family, layer, 0, None)?;
        let mut rule = w::FWPM_FILTER_CONDITION0 {
            fieldKey: w::FWPM_CONDITION_FLAGS,
            matchType: w::FWP_MATCH_FLAGS_ALL_SET,
            ..Default::default()
        };
        rule.conditionValue.r#type = w::FWP_UINT32;
        rule.conditionValue.Anonymous.uint32 = w::FWP_CONDITION_FLAG_IS_LOOPBACK;
        let local = self.add(family, layer, 1, Some(&mut rule))?;
        let mut app_id = None;
        let mut tun_id = None;
        rule.matchType = w::FWP_MATCH_EQUAL;
        if let Some(path) = program {
            let mut blob = ptr::null_mut();
            // SAFETY: terminated private snapshot path and writable blob pointer.
            check(unsafe { w::FwpmGetAppIdFromFileName0(wide(path).as_ptr(), &mut blob) })?;
            let app = Allocation::checked(blob)?;
            rule.fieldKey = w::FWPM_CONDITION_ALE_APP_ID;
            rule.conditionValue.r#type = w::FWP_BYTE_BLOB_TYPE;
            rule.conditionValue.Anonymous.byteBlob = app.0;
            app_id = Some(self.add(family, layer, 2, Some(&mut rule))?);
        }
        if let Some(mut luid) = device {
            rule.fieldKey = interface_field(layer);
            rule.conditionValue.r#type = w::FWP_UINT64;
            rule.conditionValue.Anonymous.uint64 = &mut luid;
            tun_id = Some(self.add(family, layer, 3, Some(&mut rule))?);
        }
        Ok([Some(block), Some(local), app_id, tun_id])
    }

    fn replace(&self, armed: bool, program: Option<&Path>, device: Option<u64>) -> Result<bool> {
        // SAFETY: one transaction on this newly opened engine.
        check(unsafe { w::FwpmTransactionBegin0(self.0, 0) })?;
        let mut expected = Filters::new();
        let exists = self.owns_sublayer()?;
        if armed && !exists {
            let mut name = wide("Zephyr disconnect protection");
            let mut owner = self.1.marker()?;
            let mut sub = w::FWPM_SUBLAYER0 {
                subLayerKey: SUB,
                flags: w::FWPM_SUBLAYER_FLAG_PERSISTENT,
                providerData: w::FWP_BYTE_BLOB {
                    size: u32::try_from(owner.len()).map_err(|_size| ErrorCode::Internal)?,
                    data: owner.as_mut_ptr(),
                },
                weight: 0xffff,
                ..Default::default()
            };
            sub.displayData.name = name.as_mut_ptr();
            // SAFETY: fixed record, name lives through the call.
            check(unsafe { w::FwpmSubLayerAdd0(self.0, &sub, ptr::null_mut()) })?;
        }
        for (family, layer) in LAYERS.into_iter().enumerate() {
            for slot in 0..4 {
                if self.lookup(family, slot, layer)?.is_some() {
                    // SAFETY: only the fixed key just validated in our sublayer.
                    check(unsafe { w::FwpmFilterDeleteByKey0(self.0, &key(family, slot)) })?;
                }
            }
            if armed {
                expected.extend(self.rules(family, layer, program, device)?);
            }
        }
        if !armed {
            // SAFETY: only our private sublayer, never the system defaults.
            let code = unsafe { w::FwpmSubLayerDeleteByKey0(self.0, &SUB) };
            if code != FWP_E_SUBLAYER_NOT_FOUND.cast_unsigned() {
                check(code)?;
            }
        }
        // SAFETY: commit this engine's active transaction exactly once.
        check(unsafe { w::FwpmTransactionCommit0(self.0) })?;
        *EXPECTED.lock().map_err(|_lock| ErrorCode::Internal)? = Installation {
            filters: expected,
            program: program.map(Path::to_owned),
        };
        if armed {
            self.verify()
        } else if self.owns_sublayer()? || self.readback()?.iter().any(Option::is_some) {
            Err(ErrorCode::Internal)
        } else {
            Ok(false)
        }
    }
}

// WFP filter IDs change on replacement even when the GUID and shape match.
fn matches_installation(expected: &[Option<u64>], observed: &[Option<u64>]) -> bool {
    expected.len() == 4 * LAYERS.len() && expected == observed
}

fn adapters() -> Result<BTreeMap<u32, u64>> {
    let mut table = ptr::null_mut();
    // SAFETY: writable output receives an IP Helper table.
    check(unsafe { GetIfTable2(&mut table) })?;
    if table.is_null() {
        return Err(ErrorCode::Internal);
    }
    // SAFETY: the table header gives the initialized flexible array length.
    let count = unsafe { (*table).NumEntries } as usize;
    // SAFETY: the OS allocation remains live throughout iteration.
    let first = unsafe { (*table).Table.as_ptr() };
    // SAFETY: the table contains count consecutive initialized rows.
    let rows = unsafe { std::slice::from_raw_parts(first, count) };
    let found = rows
        .iter()
        .filter(|row| matches!(row.Type, IF_TYPE_PROP_VIRTUAL | IF_TYPE_TUNNEL))
        .map(|row| {
            // SAFETY: Value is the integer representation of the initialized LUID.
            (row.InterfaceIndex, unsafe { row.InterfaceLuid.Value })
        })
        .collect();
    // SAFETY: successful GetIfTable2 allocation, no references escape.
    unsafe { FreeMibTable(table.cast()) };
    Ok(found)
}

pub(super) struct Launch {
    sid: String,
    path: PathBuf,
    before: BTreeMap<u32, u64>,
    attached: Mutex<Option<u64>>,
}

impl Launch {
    pub(super) fn prepare(path: &Path, sid: String) -> Result<Self> {
        let _lock = LOCK.lock().map_err(|_lock| ErrorCode::Internal)?;
        let engine = Engine::open(Caller::Account(&sid))?;
        let before = adapters()?;
        if engine.armed()? {
            engine.replace(true, Some(path), None)?;
        }
        drop(engine);
        Ok(Self {
            sid,
            path: path.to_owned(),
            before,
            attached: Mutex::new(None),
        })
    }
}

impl Drop for Launch {
    fn drop(&mut self) {
        if let Ok(_lock) = LOCK.lock() {
            if !EXPECTED
                .lock()
                .is_ok_and(|current| current.program.as_ref() == Some(&self.path))
            {
                return;
            }
            if let Ok(engine) = Engine::open(Caller::Account(&self.sid)) {
                if matches!(engine.armed(), Ok(true)) {
                    let _closed = engine.replace(true, None, None);
                }
            }
        }
    }
}

pub(super) fn release() -> Result<bool> {
    let _lock = LOCK.lock().map_err(|_lock| ErrorCode::Internal)?;
    Engine::open(Caller::Uninstall)?.replace(false, None, None)
}

pub(super) fn control(action: GuardAction, active: Option<&Launch>, sid: &str) -> Result<bool> {
    let _lock = LOCK.lock().map_err(|_lock| ErrorCode::Internal)?;
    if active.is_some_and(|run| run.sid != sid) {
        return Err(ErrorCode::NotAuthorized);
    }
    let engine = Engine::open(Caller::Account(sid))?;
    match action {
        GuardAction::Release => {
            let armed = engine.replace(false, None, None)?;
            if let Some(run) = active {
                *run.attached.lock().map_err(|_lock| ErrorCode::Internal)? = None;
            }
            Ok(armed)
        }
        GuardAction::Verify => engine.verify(),
        GuardAction::Arm => match active {
            None => engine.replace(true, None, None),
            Some(run) => engine.replace(
                true,
                Some(&run.path),
                *run.attached.lock().map_err(|_lock| ErrorCode::Internal)?,
            ),
        },
        GuardAction::Attach { index } => {
            if !engine.armed()? {
                return Ok(false);
            }
            let run = active.ok_or(ErrorCode::PolicyDenied)?;
            let current = adapters()?;
            let luid = current
                .get(&index)
                .copied()
                .filter(|id| *id != 0 && !run.before.values().any(|old| old == id))
                .ok_or(ErrorCode::PolicyDenied)?;
            let mut attached = run.attached.lock().map_err(|_lock| ErrorCode::Internal)?;
            if *attached != Some(luid) {
                engine.replace(true, Some(&run.path), Some(luid))?;
                *attached = Some(luid);
            }
            drop(attached);
            engine.verify()
        }
    }
}

#[cfg(test)]
#[test]
fn only_the_recorded_account_or_uninstaller_can_change_the_block() -> Result<()> {
    let owner = Caller::Account("S-1-5-21-1-2-3-1001");
    let other = Caller::Account("S-1-5-21-1-2-3-10010");
    let marker = owner.marker()?;
    assert_eq!(owner.authorize(&marker), Ok(()));
    assert_eq!(other.authorize(&marker), Err(ErrorCode::Occupied));
    assert_eq!(owner.authorize(OWNER), Err(ErrorCode::PolicyDenied));
    assert_eq!(Caller::Uninstall.authorize(OWNER), Ok(()));
    assert_eq!(Caller::Uninstall.authorize(&marker), Ok(()));
    assert_eq!(
        Caller::Uninstall.authorize(b"other"),
        Err(ErrorCode::PolicyDenied)
    );
    assert_eq!(Caller::Account("").marker(), Err(ErrorCode::NotAuthorized));
    Ok(())
}

#[cfg(test)]
#[test]
fn verify_rejects_stale_missing_and_unexpected_exceptions() {
    let expected = [Some(1), Some(2), Some(3), None].repeat(LAYERS.len());
    assert!(!matches_installation(&[], &[]));
    assert!(matches_installation(&expected, &expected));
    for (slot, replacement) in [(2, Some(4)), (2, None), (3, Some(5))] {
        let mut changed = expected.clone();
        let Some(entry) = changed.get_mut(slot) else {
            unreachable!()
        };
        *entry = replacement;
        assert!(!matches_installation(&expected, &changed));
    }
}

#[cfg(test)]
#[test]
fn persistent_keys_are_disjoint_across_families_and_sublayer() {
    let mut keys = vec![SUB];
    for family in 0..LAYERS.len() {
        for slot in 0..4 {
            let id = key(family, slot);
            assert!(keys.iter().all(|old| !same(*old, id)));
            keys.push(id);
        }
    }
}

//! Install the container, inherited-handle allowlist and single-process job
//! atomically at creation. No unsandboxed fallback or command interpreter.
use super::{check_active, denied, Check, File, OsString};
use std::{
    io,
    mem::{size_of, size_of_val},
    os::windows::{
        ffi::OsStrExt as _,
        io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle},
    },
    ptr,
    time::Instant,
};
use windows_sys::Win32::{
    Foundation::{DuplicateHandle, DUPLICATE_SAME_ACCESS, WAIT_OBJECT_0, WAIT_TIMEOUT},
    Security::SECURITY_CAPABILITIES,
    System::{
        JobObjects::{
            CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        },
        SystemInformation::GetWindowsDirectoryW,
        Threading::{
            CreateProcessW, DeleteProcThreadAttributeList, GetCurrentProcess, GetExitCodeProcess,
            InitializeProcThreadAttributeList, UpdateProcThreadAttribute, WaitForSingleObject,
            CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, EXTENDED_STARTUPINFO_PRESENT,
            PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_JOB_LIST,
            PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES, STARTF_USESTDHANDLES, STARTUPINFOEXW,
        },
    },
};

fn job() -> io::Result<OwnedHandle> {
    // SAFETY: no name or custom security attributes; the job is not inheritable.
    let raw = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: successful creation transfers ownership to the calling process.
    let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags =
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
    limits.BasicLimitInformation.ActiveProcessLimit = 1;
    let size = u32::try_from(size_of_val(&limits)).map_err(io::Error::other)?;
    // SAFETY: extended limit information is the typed buffer for this class.
    if unsafe {
        SetInformationJobObject(
            raw,
            JobObjectExtendedLimitInformation,
            ptr::from_ref(&limits).cast(),
            size,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(handle)
}

fn inherit(file: &File) -> io::Result<OwnedHandle> {
    // SAFETY: borrowed pseudo-handle to our own process.
    let process = unsafe { GetCurrentProcess() };
    let mut output = ptr::null_mut();
    // SAFETY: file remains open and output receives the new inheritable duplicate.
    if unsafe {
        DuplicateHandle(
            process,
            file.as_raw_handle(),
            process,
            &mut output,
            0,
            1,
            DUPLICATE_SAME_ACCESS,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: DuplicateHandle succeeded and the duplicate has one owner.
    Ok(unsafe { OwnedHandle::from_raw_handle(output) })
}

struct Attributes<'a> {
    storage: Vec<usize>,
    _values: std::marker::PhantomData<&'a ()>,
}

impl<'a> Attributes<'a> {
    fn new() -> io::Result<Self> {
        let mut size = 0;
        // SAFETY: null is the documented size query for three attributes.
        unsafe { InitializeProcThreadAttributeList(ptr::null_mut(), 3, 0, &mut size) };
        if size == 0 {
            return Err(denied());
        }
        let mut storage = vec![0usize; size.div_ceil(size_of::<usize>())];
        // SAFETY: storage is pointer aligned and covers the requested byte size.
        if unsafe {
            InitializeProcThreadAttributeList(storage.as_mut_ptr().cast(), 3, 0, &mut size)
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            storage,
            _values: std::marker::PhantomData,
        })
    }

    // SAFETY: value must match the native attribute and outlive the list.
    unsafe fn add<T>(&mut self, key: u32, value: &'a T) -> io::Result<()> {
        // SAFETY: the caller supplies the corresponding typed value; the
        // borrow is retained until the list is deleted after CreateProcessW.
        if unsafe {
            UpdateProcThreadAttribute(
                self.storage.as_mut_ptr().cast(),
                0,
                key as usize,
                ptr::from_ref(value).cast(),
                size_of_val(value),
                ptr::null_mut(),
                ptr::null(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for Attributes<'_> {
    fn drop(&mut self) {
        // SAFETY: only an initialized list owns this stable allocation.
        unsafe { DeleteProcThreadAttributeList(self.storage.as_mut_ptr().cast()) };
    }
}

fn environment() -> io::Result<Vec<u16>> {
    let mut root = [0u16; 260];
    // SAFETY: root has room for 260 UTF-16 code units.
    let n = unsafe { GetWindowsDirectoryW(root.as_mut_ptr(), 260) } as usize;
    if n == 0 || n >= root.len() {
        return Err(denied());
    }
    Ok("SystemRoot="
        .encode_utf16()
        .chain(root.get(..n).ok_or_else(denied)?.iter().copied())
        .chain([0, 0])
        .collect())
}

fn command_line(args: &[OsString]) -> io::Result<Vec<u16>> {
    if args.is_empty() {
        return Err(denied());
    }
    let mut line = String::from("check.exe");
    for arg in args {
        let word = arg.to_str().ok_or_else(denied)?;
        if word.is_empty()
            || !word
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        {
            return Err(denied());
        }
        line.push(' ');
        line.push_str(word);
    }
    Ok(line.encode_utf16().chain([0]).collect())
}

fn spawn(
    check: &Check,
    args: &[OsString],
    input: &File,
    owner: &OwnedHandle,
) -> io::Result<OwnedHandle> {
    let app: Vec<_> = check.exe.as_os_str().encode_wide().chain([0]).collect();
    let cwd: Vec<_> = check.work.as_os_str().encode_wide().chain([0]).collect();
    let mut line = command_line(args)?;
    let env = environment()?;
    let stdin = inherit(input)?;
    let null = inherit(&File::options().write(true).open("NUL")?)?;
    let handles = [stdin.as_raw_handle(), null.as_raw_handle()];
    let jobs = [owner.as_raw_handle()];
    let caps = SECURITY_CAPABILITIES {
        AppContainerSid: check.profile.sid,
        ..Default::default()
    };
    let mut attrs = Attributes::new()?;
    // SAFETY: caps is the SDK structure and the profile owns its sole SID.
    unsafe { attrs.add(PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES, &caps)? };
    // SAFETY: both entries are inheritable live handles, with no pseudo-handles.
    unsafe { attrs.add(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, &handles)? };
    // SAFETY: the sole live job has assign and terminate rights.
    unsafe { attrs.add(PROC_THREAD_ATTRIBUTE_JOB_LIST, &jobs)? };
    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = u32::try_from(size_of_val(&startup)).map_err(io::Error::other)?;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = stdin.as_raw_handle();
    startup.StartupInfo.hStdOutput = null.as_raw_handle();
    startup.StartupInfo.hStdError = null.as_raw_handle();
    startup.lpAttributeList = attrs.storage.as_mut_ptr().cast();
    let mut info = PROCESS_INFORMATION::default();
    let flags = EXTENDED_STARTUPINFO_PRESENT | CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT;
    // SAFETY: paths and writable command line are terminated; env has a double
    // terminator. The list, inputs and startup structure outlive this call.
    if unsafe {
        CreateProcessW(
            app.as_ptr(),
            line.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            1,
            flags,
            env.as_ptr().cast(),
            cwd.as_ptr(),
            &raw const startup.StartupInfo,
            &mut info,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: successful creation transferred two distinct owned handles.
    drop(unsafe { OwnedHandle::from_raw_handle(info.hThread) });
    // SAFETY: the process handle remains owned by the caller.
    Ok(unsafe { OwnedHandle::from_raw_handle(info.hProcess) })
}

pub(super) fn run(
    check: &Check,
    args: &[OsString],
    input: &File,
    active: &dyn Fn() -> bool,
) -> io::Result<()> {
    let owner = job()?;
    check_active(active)?;
    let process = spawn(check, args, input, &owner)?;
    let start = Instant::now();
    loop {
        let cancelled = !active();
        if cancelled || start.elapsed() >= crate::probe::PROBE_TIMEOUT {
            drop(owner);
            // SAFETY: job close terminates its only process; wait for file release.
            unsafe { WaitForSingleObject(process.as_raw_handle(), 5000) };
            return Err(if cancelled {
                io::ErrorKind::Interrupted
            } else {
                io::ErrorKind::TimedOut
            }
            .into());
        }
        // SAFETY: the child handle remains live through wait and exit query.
        match unsafe { WaitForSingleObject(process.as_raw_handle(), 10) } {
            WAIT_TIMEOUT => {}
            WAIT_OBJECT_0 => break,
            _ => return Err(io::Error::last_os_error()),
        }
    }
    let mut code = 1;
    // SAFETY: the process is signalled and code receives its exit status.
    if unsafe { GetExitCodeProcess(process.as_raw_handle(), &mut code) } == 0 || code != 0 {
        return Err(crate::invalid());
    }
    check_active(active)
}

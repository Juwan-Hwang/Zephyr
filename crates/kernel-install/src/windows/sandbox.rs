//! One fresh `AppContainer` per pair of bundled checks. Only grant access on
//! staging objects, never on the installed executable or live providers.
mod process;
use super::{denied, sid_text, user_sid, Descriptor};
use crate::{probe::check_active, provider_file::open_below};
use aes_gcm::aead::Generate as _;
use sha2::{Digest as _, Sha256};
use std::{
    ffi::OsString,
    fs::File,
    io::{self, Read as _, Write as _},
    os::windows::fs::{FileExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
    ptr,
};
use windows_sys::Win32::{
    Security::{
        FreeSid,
        Isolation::{CreateAppContainerProfile, DeleteAppContainerProfile},
        PSID,
    },
    Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_SHARE_READ, READ_CONTROL, WRITE_DAC,
    },
};

struct Profile {
    name: Vec<u16>,
    sid: PSID,
}

impl Profile {
    fn create() -> io::Result<Self> {
        let random = <[u8; 16]>::try_generate().map_err(|_rng| denied())?;
        let name: Vec<_> = format!("Zephyr.Check.{}", hex::encode(random))
            .encode_utf16()
            .chain([0])
            .collect();
        let mut sid = ptr::null_mut();
        // SAFETY: name is terminated, sid is writable, and the empty capability
        // array deliberately grants neither internet nor private network access.
        let result = unsafe {
            CreateAppContainerProfile(
                name.as_ptr(),
                name.as_ptr(),
                name.as_ptr(),
                ptr::null(),
                0,
                &mut sid,
            )
        };
        if result != 0 || sid.is_null() {
            return Err(denied());
        }
        Ok(Self { name, sid })
    }

    fn remove(&mut self) -> io::Result<()> {
        if !self.name.is_empty() {
            // SAFETY: only the unique profile successfully created above is removed.
            if unsafe { DeleteAppContainerProfile(self.name.as_ptr()) } != 0 {
                return Err(denied());
            }
            self.name.clear();
        }
        Ok(())
    }
}

impl Drop for Profile {
    fn drop(&mut self) {
        let _ = self.remove();
        // SAFETY: CreateAppContainerProfile transferred this allocation to us.
        unsafe { FreeSid(self.sid) };
    }
}

fn grant(path: &Path, directory: bool, policy: &Descriptor) -> io::Result<File> {
    let held = File::options()
        .access_mode(READ_CONTROL | WRITE_DAC | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    if directory {
        super::directory_identity(&held)?;
    } else {
        super::verify_file(&held)?;
    }
    policy.apply(&held)?;
    policy.verify(&held, directory)?;
    Ok(held)
}

fn copy_binary(source: &File, path: &Path, active: &dyn Fn() -> bool) -> io::Result<()> {
    let mut output = super::create_for_delivery(path)?;
    super::protect(&output)?;
    let size = source.metadata()?.len();
    if !(1..=crate::MAX_UNPACKED).contains(&size) {
        return Err(denied());
    }
    let mut offset = 0;
    let mut block = [0; 16384];
    while offset < size {
        check_active(active)?;
        let count = source.seek_read(&mut block, offset)?;
        offset += count as u64;
        if count == 0 || offset > size {
            return Err(denied());
        }
        output.write_all(block.get(..count).ok_or_else(denied)?)?;
    }
    output.sync_all()
}

pub(crate) struct Check {
    profile: Profile,
    work: PathBuf,
    exe: PathBuf,
    _held: Vec<File>,
}

impl Check {
    pub(crate) fn new<'a>(
        work: &Path,
        source: &File,
        expected: &str,
        dependencies: impl Iterator<Item = &'a String>,
        active: &dyn Fn() -> bool,
    ) -> io::Result<Self> {
        check_active(active)?;
        let profile = Profile::create()?;
        // SAFETY: profile retains the SID through the conversion.
        let sid = unsafe { sid_text(profile.sid)? };
        let user = user_sid()?;
        let policy = |rights: &str| {
            Descriptor::parse(&format!(
                "D:P(A;;FA;;;SY)(A;;FA;;;{user})(A;;{rights};;;{sid})"
            ))
        };
        let read = policy("FR")?;
        let execute = policy("FRFX")?;
        // Keep the executable out of the dependency tree's DLL search location.
        let binary = work.join(".zephyr-check");
        std::fs::create_dir(&binary)?;
        let exe = binary.join("check.exe");
        copy_binary(source, &exe, active)?;
        let mut held = vec![
            grant(work, true, &execute)?,
            grant(&binary, true, &execute)?,
            grant(&exe, false, &execute)?,
        ];
        let mut input = open_below(&binary, "check.exe")?;
        let mut hash = Sha256::new();
        let mut block = [0; 16384];
        loop {
            check_active(active)?;
            let count = input.read(&mut block)?;
            if count == 0 {
                break;
            }
            hash.update(block.get(..count).ok_or_else(denied)?);
        }
        if hex::encode(hash.finalize()) != expected {
            return Err(denied());
        }
        held.push(input);
        let mut directories = std::collections::BTreeSet::new();
        for relative in dependencies {
            check_active(active)?;
            let pinned = crate::provider_file::held_path(work, relative)?;
            for path in pinned.path.ancestors().skip(1).take_while(|p| *p != work) {
                if !path.starts_with(work) {
                    return Err(denied());
                }
                if directories.insert(path.to_owned()) {
                    held.push(grant(path, true, &execute)?);
                }
            }
            held.push(grant(&pinned.path, false, &read)?);
            pinned.confirm()?;
        }
        Ok(Self {
            profile,
            exe,
            work: work.to_owned(),
            _held: held,
        })
    }

    pub(crate) fn run(
        &self,
        args: &[OsString],
        input: &File,
        active: &dyn Fn() -> bool,
    ) -> io::Result<()> {
        process::run(self, args, input, active)
    }

    pub(crate) fn close(mut self) -> io::Result<()> {
        self.profile.remove()
    }
}

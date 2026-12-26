//! Native Windows implementation of the ACL runner.

use std::ffi::{OsStr, OsString, c_void};
use std::io;
use std::mem::{offset_of, size_of, size_of_val};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};

use sha2::{Digest, Sha256};
use windows_sys::Win32::Foundation::{
    HANDLE, HANDLE_FLAG_INHERIT, LocalFree, SetHandleInformation, WAIT_ABANDONED, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSidToSidW, DENY_ACCESS, EXPLICIT_ACCESS_W, GRANT_ACCESS, GetNamedSecurityInfoW,
    REVOKE_ACCESS, SE_FILE_OBJECT, SetEntriesInAclW, SetNamedSecurityInfoW, TRUSTEE_IS_SID,
    TRUSTEE_IS_UNKNOWN,
};
use windows_sys::Win32::Security::{
    ACL, ACL_REVISION, AddMandatoryAce, CONTAINER_INHERIT_ACE, CopySid, CreateRestrictedToken,
    CreateWellKnownSid, DACL_SECURITY_INFORMATION, DISABLE_MAX_PRIVILEGE, EqualSid, GetAce,
    GetLengthSid, GetTokenInformation, InitializeAcl, LABEL_SECURITY_INFORMATION, PSID,
    SID_AND_ATTRIBUTES, SUB_CONTAINERS_AND_OBJECTS_INHERIT, SetTokenInformation,
    TOKEN_ADJUST_DEFAULT, TOKEN_ASSIGN_PRIMARY, TOKEN_DEFAULT_DACL, TOKEN_DUPLICATE, TOKEN_GROUPS,
    TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TokenDefaultDacl, TokenGroups, TokenIntegrityLevel,
    WRITE_RESTRICTED, WinLowLabelSid, WinWorldSid,
};
use windows_sys::Win32::Storage::FileSystem::{DELETE, FILE_DELETE_CHILD, FILE_GENERIC_WRITE};
use windows_sys::Win32::System::Console::{
    GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use windows_sys::Win32::System::Threading::{
    CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateMutexW, CreateProcessAsUserW,
    GetCurrentProcess, GetExitCodeProcess, OpenProcessToken, PROCESS_INFORMATION, ReleaseMutex,
    ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOW, TerminateProcess, WaitForSingleObject,
};

const LOGON_ID: u32 = 0xc0000000;
const INTEGRITY: u32 = 0x20;
const LOW_LABEL_POLICY: u32 = 1;
const LABEL_ACE: u8 = 0x11;
const GRANT_MASK: u32 = (FILE_GENERIC_WRITE | DELETE | FILE_DELETE_CHILD) & !0x20000;

fn checked(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn win32(code: u32) -> io::Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code as i32))
    }
}

fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(Some(0)).collect()
}

fn aligned(bytes: usize) -> Vec<usize> {
    vec![0; bytes.div_ceil(size_of::<usize>())]
}

#[derive(Clone)]
struct Sid(Vec<usize>);

impl Sid {
    fn raw(&self) -> PSID {
        self.0.as_ptr() as PSID
    }

    fn copy(raw: PSID) -> io::Result<Self> {
        // SAFETY: callers supply a live SID returned by a Win32 security API.
        let length = unsafe { GetLengthSid(raw) };
        if length == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut data = aligned(length as usize);
        checked(unsafe { CopySid(length, data.as_mut_ptr().cast(), raw) })?;
        Ok(Self(data))
    }

    fn known(kind: i32) -> io::Result<Self> {
        let mut data = aligned(68);
        let mut length = 68;
        // SAFETY: the aligned buffer has SECURITY_MAX_SID_SIZE bytes.
        checked(unsafe {
            CreateWellKnownSid(kind, null_mut(), data.as_mut_ptr().cast(), &mut length)
        })?;
        Ok(Self(data))
    }

    fn parse(value: &str) -> io::Result<Self> {
        let name = wide(OsStr::new(value));
        let mut raw = null_mut();
        checked(unsafe { ConvertStringSidToSidW(name.as_ptr(), &mut raw) })?;
        let result = Self::copy(raw);
        // SAFETY: ConvertStringSidToSidW allocated this SID.
        unsafe {
            LocalFree(raw);
        }
        result
    }
}

fn owned(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the caller transfers a newly opened handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

struct LocalAllocation(*mut c_void);
impl Drop for LocalAllocation {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the pointer was allocated by a security API using LocalAlloc.
            unsafe {
                LocalFree(self.0);
            }
        }
    }
}

fn token_info(token: HANDLE, class: i32) -> io::Result<Vec<usize>> {
    let mut length = 0;
    unsafe {
        GetTokenInformation(token, class, null_mut(), 0, &mut length);
    }
    if length == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut buffer = aligned(length as usize);
    checked(unsafe {
        GetTokenInformation(
            token,
            class,
            buffer.as_mut_ptr().cast(),
            length,
            &mut length,
        )
    })?;
    Ok(buffer)
}

fn logon_sid(token: HANDLE) -> io::Result<Sid> {
    let data = token_info(token, TokenGroups)?;
    let groups = data.as_ptr().cast::<TOKEN_GROUPS>();
    // SAFETY: GetTokenInformation returned a TOKEN_GROUPS buffer. Check the
    // array bounds before reading its variable-length Groups member.
    let count = unsafe { (*groups).GroupCount as usize };
    let start = offset_of!(TOKEN_GROUPS, Groups);
    if start.saturating_add(count.saturating_mul(size_of::<SID_AND_ATTRIBUTES>()))
        > data.len() * size_of::<usize>()
    {
        return Err(io::Error::other("invalid token group list"));
    }
    let entries = unsafe { std::slice::from_raw_parts((*groups).Groups.as_ptr(), count) };
    for group in entries {
        if group.Attributes & LOGON_ID == LOGON_ID {
            return Sid::copy(group.Sid);
        }
    }
    Err(io::Error::other("process token has no logon SID"))
}

fn access(sid: &Sid, mode: i32, mask: u32, inheritance: u32) -> EXPLICIT_ACCESS_W {
    let mut entry = EXPLICIT_ACCESS_W {
        grfAccessPermissions: mask,
        grfAccessMode: mode,
        grfInheritance: inheritance,
        ..Default::default()
    };
    entry.Trustee.TrusteeForm = TRUSTEE_IS_SID;
    entry.Trustee.TrusteeType = TRUSTEE_IS_UNKNOWN;
    entry.Trustee.ptstrName = sid.raw().cast();
    entry
}

fn merge_acl(old: *const ACL, entries: &[EXPLICIT_ACCESS_W]) -> io::Result<LocalAllocation> {
    let mut result = null_mut();
    win32(unsafe { SetEntriesInAclW(entries.len() as u32, entries.as_ptr(), old, &mut result) })?;
    if result.is_null() {
        return Err(io::Error::other("empty merged ACL"));
    }
    Ok(LocalAllocation(result.cast()))
}

fn exact_ace(acl: *const ACL, kind: u8, flags: u8, mask: u32, sid: &Sid) -> bool {
    if acl.is_null() {
        return false;
    }
    // SAFETY: acl is owned by a live security descriptor; GetAce validates the index.
    let count = unsafe { (*acl).AceCount };
    for index in 0..count {
        let mut ace: *mut c_void = null_mut();
        if unsafe { GetAce(acl, index.into(), &mut ace) } == 0 || ace.is_null() {
            continue;
        }
        let bytes = ace.cast::<u8>();
        let header = unsafe { &*bytes.cast::<windows_sys::Win32::Security::ACE_HEADER>() };
        if header.AceSize < 12 || header.AceType != kind || header.AceFlags != flags {
            continue;
        }
        let actual_mask = unsafe { *bytes.add(4).cast::<u32>() };
        if actual_mask == mask && unsafe { EqualSid(bytes.add(8).cast(), sid.raw()) } != 0 {
            return true;
        }
    }
    false
}

struct PathLock(OwnedHandle);
impl PathLock {
    fn new(path: &Path) -> io::Result<Self> {
        let hash = Sha256::digest(path.as_os_str().to_string_lossy().to_lowercase().as_bytes());
        let name = format!("Global\\dsh-acl-{hash:x}");
        let name = wide(OsStr::new(&name));
        let handle = owned(unsafe { CreateMutexW(null(), 0, name.as_ptr()) })?;
        let status = unsafe { WaitForSingleObject(handle.as_raw_handle(), u32::MAX) };
        if status != WAIT_OBJECT_0 && status != WAIT_ABANDONED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(handle))
    }
}
impl Drop for PathLock {
    fn drop(&mut self) {
        unsafe {
            ReleaseMutex(self.0.as_raw_handle());
        }
    }
}

fn grant(path: &Path, sid: &Sid, world: &Sid, low: &Sid) -> io::Result<()> {
    let _lock = PathLock::new(path)?;
    let name = wide(path.as_os_str());
    let mut dacl = null_mut();
    let mut label = null_mut();
    let mut descriptor = null_mut();
    win32(unsafe {
        GetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | LABEL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            &mut dacl,
            &mut label,
            &mut descriptor,
        )
    })?;
    let _descriptor = LocalAllocation(descriptor);
    if dacl.is_null() {
        return Err(io::Error::other("workspace has an unrestricted DACL"));
    }
    if exact_ace(dacl, 0, 3, GRANT_MASK, sid)
        && exact_ace(dacl, 1, 2, FILE_DELETE_CHILD, world)
        && exact_ace(label, LABEL_ACE, 3, LOW_LABEL_POLICY, low)
    {
        return Ok(());
    }
    let merged = merge_acl(
        dacl,
        &[
            access(world, DENY_ACCESS, FILE_DELETE_CHILD, CONTAINER_INHERIT_ACE),
            access(
                sid,
                GRANT_ACCESS,
                GRANT_MASK,
                SUB_CONTAINERS_AND_OBJECTS_INHERIT,
            ),
        ],
    )?;
    let label_size = 8 + 8 + unsafe { GetLengthSid(low.raw()) } as usize;
    let mut label_acl = aligned(label_size);
    let label_ptr = label_acl.as_mut_ptr().cast::<ACL>();
    checked(unsafe { InitializeAcl(label_ptr, label_size as u32, ACL_REVISION) })?;
    checked(unsafe { AddMandatoryAce(label_ptr, ACL_REVISION, 3, LOW_LABEL_POLICY, low.raw()) })?;
    win32(unsafe {
        SetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | LABEL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            merged.0.cast(),
            label_ptr,
        )
    })
}

fn revoke(path: &Path, sid: &Sid) -> io::Result<()> {
    let _lock = PathLock::new(path)?;
    let name = wide(path.as_os_str());
    let mut dacl = null_mut();
    let mut descriptor = null_mut();
    win32(unsafe {
        GetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            &mut dacl,
            null_mut(),
            &mut descriptor,
        )
    })?;
    let _descriptor = LocalAllocation(descriptor);
    if dacl.is_null() {
        return Err(io::Error::other("private temp has an unrestricted DACL"));
    }
    let merged = merge_acl(dacl, &[access(sid, REVOKE_ACCESS, 0, 0)])?;
    win32(unsafe {
        SetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            merged.0.cast(),
            null_mut(),
        )
    })
}

fn workspace_sid(path: &Path, temp: bool) -> io::Result<Sid> {
    let mut hash = Sha256::new();
    if temp {
        hash.update(b"temp\0");
    }
    hash.update(path.as_os_str().to_string_lossy().as_bytes());
    let digest = hash.finalize();
    let number = |bytes: [u8; 4]| (u32::from_le_bytes(bytes) % ((1 << 30) - 1)) + 1;
    let first = number([digest[0], digest[1], digest[2], digest[3]]);
    let second = number([digest[4], digest[5], digest[6], digest[7]]);
    Sid::parse(&format!(
        "S-1-4-{first}-{second}{}",
        if temp { "-1" } else { "" }
    ))
}

fn restricted_token(write_sids: &[Sid], world: &Sid, low: &Sid) -> io::Result<OwnedHandle> {
    let mut raw = null_mut();
    checked(unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_ADJUST_DEFAULT | TOKEN_ASSIGN_PRIMARY,
            &mut raw,
        )
    })?;
    let token = owned(raw)?;
    let logon = logon_sid(token.as_raw_handle())?;
    let mut restricting = vec![
        SID_AND_ATTRIBUTES {
            Sid: logon.raw(),
            Attributes: 0,
        },
        SID_AND_ATTRIBUTES {
            Sid: world.raw(),
            Attributes: 0,
        },
    ];
    restricting.extend(write_sids.iter().map(|sid| SID_AND_ATTRIBUTES {
        Sid: sid.raw(),
        Attributes: 0,
    }));
    let mut raw = null_mut();
    checked(unsafe {
        CreateRestrictedToken(
            token.as_raw_handle(),
            DISABLE_MAX_PRIVILEGE | WRITE_RESTRICTED,
            0,
            null(),
            0,
            null(),
            restricting.len() as u32,
            restricting.as_ptr(),
            &mut raw,
        )
    })?;
    let restricted = owned(raw)?;
    let label = TOKEN_MANDATORY_LABEL {
        Label: SID_AND_ATTRIBUTES {
            Sid: low.raw(),
            Attributes: INTEGRITY,
        },
    };
    checked(unsafe {
        SetTokenInformation(
            restricted.as_raw_handle(),
            TokenIntegrityLevel,
            (&label as *const TOKEN_MANDATORY_LABEL).cast(),
            (size_of::<TOKEN_MANDATORY_LABEL>() + GetLengthSid(low.raw()) as usize) as u32,
        )
    })?;
    let info = token_info(restricted.as_raw_handle(), TokenDefaultDacl)?;
    let old = unsafe { (*info.as_ptr().cast::<TOKEN_DEFAULT_DACL>()).DefaultDacl };
    if old.is_null() {
        return Err(io::Error::other("token has no default DACL"));
    }
    let default_sid = write_sids.last().unwrap_or(world);
    let merged = merge_acl(old, &[access(default_sid, GRANT_ACCESS, 0x1f01ff, 0)])?;
    let dacl = TOKEN_DEFAULT_DACL {
        DefaultDacl: merged.0.cast(),
    };
    checked(unsafe {
        SetTokenInformation(
            restricted.as_raw_handle(),
            TokenDefaultDacl,
            (&dacl as *const TOKEN_DEFAULT_DACL).cast(),
            size_of::<TOKEN_DEFAULT_DACL>() as u32,
        )
    })?;
    Ok(restricted)
}

struct PrivateTemp(PathBuf, Option<Sid>);
impl PrivateTemp {
    fn new() -> io::Result<Self> {
        let path = std::env::temp_dir().join(format!("dsh-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&path)?;
        match path.canonicalize() {
            Ok(path) => Ok(Self(path, None)),
            Err(error) => {
                let _ = std::fs::remove_dir(&path);
                Err(error)
            }
        }
    }
}
impl Drop for PrivateTemp {
    fn drop(&mut self) {
        if let Some(sid) = &self.1 {
            if let Err(error) = revoke(&self.0, sid) {
                eprintln!("windows-acl-run: private temp revocation: {error}");
            }
        }
        if let Err(error) = std::fs::remove_dir_all(&self.0) {
            eprintln!("windows-acl-run: private temp cleanup: {error}");
        }
    }
}

fn directory(path: &Path) -> io::Result<PathBuf> {
    if !path.is_absolute() {
        return Err(io::Error::other("root must be absolute"));
    }
    let path = path.canonicalize()?;
    if !path.is_dir() {
        return Err(io::Error::other("root must be a directory"));
    }
    if path.to_str().is_none() {
        return Err(io::Error::other("root must be Unicode"));
    }
    Ok(path)
}

// Quote according to the Windows C runtime argv rules, including trailing
// backslashes before the closing quote.
fn command_line(args: &[OsString]) -> io::Result<Vec<u16>> {
    let mut line = Vec::new();
    for (index, arg) in args.iter().enumerate() {
        if index != 0 {
            line.push(b' ' as u16);
        }
        line.push(b'"' as u16);
        let mut slashes = 0;
        for ch in arg.encode_wide() {
            if ch == 0 {
                return Err(io::Error::other("NUL in command argument"));
            }
            if ch == b'\\' as u16 {
                slashes += 1;
                continue;
            }
            if ch == b'"' as u16 {
                line.extend(std::iter::repeat_n(b'\\' as u16, slashes * 2 + 1));
            } else {
                line.extend(std::iter::repeat_n(b'\\' as u16, slashes));
            }
            slashes = 0;
            line.push(ch);
        }
        line.extend(std::iter::repeat_n(b'\\' as u16, slashes * 2));
        line.push(b'"' as u16);
    }
    line.push(0);
    Ok(line)
}

fn environment(temp: Option<&Path>) -> io::Result<Vec<u16>> {
    let mut vars: Vec<(OsString, OsString)> = std::env::vars_os()
        .filter(|(key, _)| {
            temp.is_none()
                || !matches!(
                    key.to_string_lossy().to_ascii_uppercase().as_str(),
                    "TMP" | "TEMP"
                )
        })
        .collect();
    if let Some(temp) = temp {
        vars.push(("TMP".into(), temp.as_os_str().into()));
        vars.push(("TEMP".into(), temp.as_os_str().into()));
    }
    vars.sort_by_key(|(key, _)| key.to_string_lossy().to_ascii_uppercase());
    let mut block = Vec::new();
    for (key, value) in vars {
        let key: Vec<_> = key.encode_wide().collect();
        let value: Vec<_> = value.encode_wide().collect();
        if key.contains(&0) || value.contains(&0) {
            return Err(io::Error::other("NUL in environment"));
        }
        block.extend(key);
        block.push(b'=' as u16);
        block.extend(value);
        block.push(0);
    }
    block.push(0);
    Ok(block)
}

fn launch(token: &OwnedHandle, args: &[OsString], temp: Option<&Path>) -> io::Result<u32> {
    let mut line = command_line(args)?;
    let env = environment(temp)?;
    let job = owned(unsafe { CreateJobObjectW(null(), null()) })?;
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    checked(unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of_val(&limits) as u32,
        )
    })?;
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        dwFlags: STARTF_USESTDHANDLES,
        hStdInput: unsafe { GetStdHandle(STD_INPUT_HANDLE) },
        hStdOutput: unsafe { GetStdHandle(STD_OUTPUT_HANDLE) },
        hStdError: unsafe { GetStdHandle(STD_ERROR_HANDLE) },
        ..Default::default()
    };
    for handle in [startup.hStdInput, startup.hStdOutput, startup.hStdError] {
        if handle.is_null() || handle == (-1isize as HANDLE) {
            return Err(io::Error::other("missing standard stream"));
        }
        checked(unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) })?;
    }
    let mut info = PROCESS_INFORMATION::default();
    // The child is suspended until it belongs to the kill-on-close job.
    checked(unsafe {
        CreateProcessAsUserW(
            token.as_raw_handle(),
            null(),
            line.as_mut_ptr(),
            null(),
            null(),
            1,
            CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT,
            env.as_ptr().cast(),
            null(),
            &startup,
            &mut info,
        )
    })?;
    let process = owned(info.hProcess)?;
    let thread = owned(info.hThread)?;
    if let Err(error) =
        checked(unsafe { AssignProcessToJobObject(job.as_raw_handle(), process.as_raw_handle()) })
    {
        unsafe {
            TerminateProcess(process.as_raw_handle(), 127);
        }
        return Err(error);
    }
    if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
        return Err(io::Error::last_os_error());
    }
    if unsafe { WaitForSingleObject(process.as_raw_handle(), u32::MAX) } != WAIT_OBJECT_0 {
        return Err(io::Error::last_os_error());
    }
    let mut code = 0;
    checked(unsafe { GetExitCodeProcess(process.as_raw_handle(), &mut code) })?;
    Ok(code)
}

pub fn run(args: impl Iterator<Item = OsString>) -> io::Result<u32> {
    let mut args = args;
    let mut workspace = None;
    let mut mode = None;
    let mut extras = Vec::new();
    loop {
        let flag = args.next().ok_or_else(|| io::Error::other("missing --"))?;
        if flag == "--" {
            break;
        }
        let value = args
            .next()
            .ok_or_else(|| io::Error::other("missing option value"))?;
        match flag.to_str() {
            Some("--workspace") if workspace.is_none() => workspace = Some(PathBuf::from(value)),
            Some("--mode") if mode.is_none() => mode = Some(value),
            Some("--root") => extras.push(PathBuf::from(value)),
            _ => return Err(io::Error::other("unknown or repeated option")),
        }
    }
    let command: Vec<_> = args.collect();
    if command.first().is_none_or(|arg| arg.is_empty()) {
        return Err(io::Error::other("missing command"));
    }
    let workspace = directory(&workspace.ok_or_else(|| io::Error::other("missing workspace"))?)?;
    let mode = mode.ok_or_else(|| io::Error::other("missing mode"))?;
    let writable = match mode.to_str() {
        Some("read-only") if extras.is_empty() => false,
        Some("workspace-write") => true,
        _ => return Err(io::Error::other("invalid mode or roots")),
    };
    let world = Sid::known(WinWorldSid)?;
    let low = Sid::known(WinLowLabelSid)?;
    let mut sids = Vec::new();
    let temp = if writable {
        let mut roots = vec![workspace.clone()];
        for root in extras {
            let root = directory(&root)?;
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
        let mut temp = PrivateTemp::new()?;
        if roots.iter().any(|root| temp.0.starts_with(root)) {
            return Err(io::Error::other(
                "private temp must be outside writable roots",
            ));
        }
        for root in roots {
            let sid = workspace_sid(&root, false)?;
            grant(&root, &sid, &world, &low)?;
            sids.push(sid);
        }
        let sid = workspace_sid(&temp.0, true)?;
        temp.1 = Some(sid.clone());
        grant(&temp.0, &sid, &world, &low)?;
        sids.push(sid);
        Some(temp)
    } else {
        None
    };
    let token = restricted_token(&sids, &world, &low)?;
    launch(&token, &command, temp.as_ref().map(|temp| temp.0.as_path()))
}

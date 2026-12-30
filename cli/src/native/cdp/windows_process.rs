//! Launch owned Chrome in a Windows Job Object, assigning it at creation so
//! no child can escape between spawn and assignment. Only the daemon owns the
//! job handle: even terminating the daemon forcibly closes the job and kills
//! Chrome's entire process tree.
//!
//! Headless Chrome uses a private desktop in the current window station. Some
//! Chromium versions (including 150) let DWM draw backgrounds for hidden HWNDs
//! on the interactive desktop (#1498). A private desktop contains those
//! surfaces, including windows created later through CDP, without disabling
//! GPU rendering or changing headed/external browsers.

use std::ffi::{c_void, OsStr};
use std::fs::{File, OpenOptions};
use std::io;
use std::marker::PhantomData;
use std::mem::{size_of, size_of_val};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::ExitStatusExt;
use std::path::Path;
use std::process::ExitStatus;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{
    DuplicateHandle, DUPLICATE_SAME_ACCESS, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::{
    AddAccessAllowedAce, AllocateAndInitializeSid, FreeSid, GetLengthSid, GetTokenInformation,
    GetUserObjectSecurity, InitializeAcl, InitializeSecurityDescriptor, SetSecurityDescriptorDacl,
    TokenUser, ACL, ACL_REVISION, DACL_SECURITY_INFORMATION, SECURITY_ATTRIBUTES,
    SECURITY_DESCRIPTOR, SID, SID_IDENTIFIER_AUTHORITY, TOKEN_QUERY,
};
use windows_sys::Win32::Storage::FileSystem::READ_CONTROL;
use windows_sys::Win32::System::JobObjects::{
    CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
    TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, CreateDesktopW, DESKTOP_CREATEWINDOW, DESKTOP_READOBJECTS, DESKTOP_WRITEOBJECTS,
    HDESK,
};
use windows_sys::Win32::System::Threading::OpenProcessToken;
use windows_sys::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, GetCurrentProcess, GetExitCodeProcess,
    InitializeProcThreadAttributeList, UpdateProcThreadAttribute, WaitForSingleObject,
    EXTENDED_STARTUPINFO_PRESENT, INFINITE, LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_JOB_LIST, STARTF_USESTDHANDLES,
    STARTUPINFOEXW,
};

/// Windows equivalent of the small `std::process::Child` surface Chrome uses.
/// The job is always terminated before its desktop and process handles close.
pub(crate) struct Child {
    process: OwnedHandle,
    job: OwnedHandle,
    _desktop: Option<Desktop>,
    pid: u32,
    pub stderr: Option<File>,
}

struct Desktop(HDESK);

impl Drop for Desktop {
    fn drop(&mut self) {
        // SAFETY: This is our private desktop handle, never selected on a thread.
        unsafe { CloseDesktop(self.0) };
    }
}

impl Child {
    pub fn spawn(program: &Path, args: &[String], headless: bool) -> io::Result<Self> {
        // Resolve relative paths without relying on CreateProcess's executable
        // search rules. Chrome discovery and --executable-path supply a path.
        let program = std::fs::canonicalize(program)?;
        let application = wide(program.as_os_str())?;
        let mut command_line = quoted(program.as_os_str())?;
        for arg in args {
            command_line.push(b' ' as u16);
            command_line.extend(quoted(OsStr::new(arg))?);
        }
        command_line.push(0);

        // SAFETY: Null security attributes create an unnamed, non-inheritable
        // job. OwnedHandle closes it on every subsequent error path.
        let job = owned(unsafe { CreateJobObjectW(null(), null()) })?;
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: limits has the layout and size required by this info class.
        check(unsafe {
            SetInformationJobObject(
                raw(&job),
                JobObjectExtendedLimitInformation,
                &limits as *const _ as *const c_void,
                size_of_val(&limits) as u32,
            )
        })?;

        let mut desktop_name = if headless {
            wide(OsStr::new(&format!(
                "agent-browser-{}",
                uuid::Uuid::new_v4()
            )))?
        } else {
            Vec::new()
        };
        let desktop = if headless {
            let security = DesktopSecurity::new()?;
            let security_attributes = security.attributes();
            // SAFETY: The unique name and security descriptor are terminated and
            // stay alive through the call. No switch-desktop permission is
            // requested or used.
            let handle = unsafe {
                CreateDesktopW(
                    desktop_name.as_ptr(),
                    null(),
                    null(),
                    0,
                    DESKTOP_CREATEWINDOW
                        | DESKTOP_READOBJECTS
                        | DESKTOP_WRITEOBJECTS
                        | READ_CONTROL,
                    &security_attributes,
                )
            };
            drop(security);
            if handle == 0 {
                return Err(io::Error::last_os_error());
            }
            Some(Desktop(handle))
        } else {
            None
        };

        let null_file = OpenOptions::new().read(true).write(true).open("NUL")?;
        let (stderr_reader, stderr_writer) = io::pipe()?;
        let null_handle = inheritable(null_file.as_raw_handle() as HANDLE)?;
        let stderr_handle = inheritable(stderr_writer.as_raw_handle() as HANDLE)?;
        // The handle allowlist excludes the job, the desktop, and all other
        // daemon handles, even when another thread is spawning concurrently.
        let handles = [raw(&null_handle), raw(&stderr_handle)];
        let jobs = [raw(&job)];
        let mut attributes = AttributeList::new(2)?;
        attributes.add(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, &handles)?;
        attributes.add(PROC_THREAD_ATTRIBUTE_JOB_LIST, &jobs)?;

        let mut startup: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
        startup.StartupInfo.cb = size_of_val(&startup) as u32;
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdInput = raw(&null_handle);
        startup.StartupInfo.hStdOutput = raw(&null_handle);
        startup.StartupInfo.hStdError = raw(&stderr_handle);
        startup.StartupInfo.lpDesktop = if headless {
            desktop_name.as_mut_ptr()
        } else {
            null_mut()
        };
        startup.lpAttributeList = attributes.as_ptr();
        let mut info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: All strings, attribute values and inherited handles stay
        // alive through CreateProcessW. The environment and cwd are inherited,
        // as with the normal Chrome Command. Job assignment is atomic with
        // process creation, including when our daemon is killed during spawn.
        check(unsafe {
            CreateProcessW(
                application.as_ptr(),
                command_line.as_mut_ptr(),
                null(),
                null(),
                1,
                EXTENDED_STARTUPINFO_PRESENT,
                null(),
                null(),
                &startup.StartupInfo,
                &mut info,
            )
        })?;
        // SAFETY: Successful CreateProcessW transfers these two valid handles
        // to us. The main thread handle is not needed after atomic job setup.
        let process = unsafe { OwnedHandle::from_raw_handle(info.hProcess as *mut c_void) };
        let _thread = unsafe { OwnedHandle::from_raw_handle(info.hThread as *mut c_void) };
        Ok(Self {
            process,
            job,
            _desktop: desktop,
            pid: info.dwProcessId,
            stderr: Some(File::from(OwnedHandle::from(stderr_reader))),
        })
    }

    pub fn id(&self) -> u32 {
        self.pid
    }

    pub fn kill(&mut self) -> io::Result<()> {
        // SAFETY: This job contains only the Chrome tree we launched.
        check(unsafe { TerminateJobObject(raw(&self.job), 1) })
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.wait_for(0)
    }

    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        self.wait_for(INFINITE)?
            .ok_or_else(|| io::Error::other("Unexpected timeout waiting for Chrome"))
    }

    fn wait_for(&self, timeout: u32) -> io::Result<Option<ExitStatus>> {
        // SAFETY: process remains owned for both API calls. Wait before reading
        // the exit code so a process exiting with STILL_ACTIVE (259) is reaped.
        match unsafe { WaitForSingleObject(raw(&self.process), timeout) } {
            WAIT_OBJECT_0 => {
                let mut code = 0;
                check(unsafe { GetExitCodeProcess(raw(&self.process), &mut code) })?;
                Ok(Some(ExitStatus::from_raw(code)))
            }
            WAIT_TIMEOUT => Ok(None),
            _ => Err(io::Error::last_os_error()),
        }
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        let _ = self.kill();
        let _ = self.wait();
    }
}

/// Attribute storage must be aligned and must outlive CreateProcessW.
struct AttributeList<'a>(Vec<usize>, PhantomData<&'a [HANDLE]>);

impl<'a> AttributeList<'a> {
    fn new(count: u32) -> io::Result<Self> {
        let mut bytes = 0;
        // SAFETY: The first call queries the required allocation size.
        unsafe { InitializeProcThreadAttributeList(null_mut(), count, 0, &mut bytes) };
        if bytes == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
        check(unsafe {
            InitializeProcThreadAttributeList(storage.as_mut_ptr().cast(), count, 0, &mut bytes)
        })?;
        Ok(Self(storage, PhantomData))
    }

    fn as_ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.0.as_mut_ptr().cast()
    }

    fn add(&mut self, key: u32, handles: &'a [HANDLE]) -> io::Result<()> {
        // SAFETY: Callers retain the handle arrays until after CreateProcessW.
        check(unsafe {
            UpdateProcThreadAttribute(
                self.as_ptr(),
                0,
                key as usize,
                handles.as_ptr().cast(),
                size_of_val(handles),
                null_mut(),
                null(),
            )
        })
    }
}

impl Drop for AttributeList<'_> {
    fn drop(&mut self) {
        // SAFETY: Only initialized lists are constructed; storage is still live.
        unsafe { DeleteProcThreadAttributeList(self.as_ptr()) };
    }
}

const SECURITY_DESCRIPTOR_REVISION: u32 = 1;

/// Append an ACE for ALL RESTRICTED APPLICATION PACKAGES (S-1-15-2-2) to the
/// desktop's DACL, granting the rights Chrome's LPAC network service needs
/// (#3126). The default DACL keeps every other grant unchanged.
/// Security attributes for the private desktop. The explicit DACL grants
/// SYSTEM, Administrators and the creating user full access (the default
/// desktop DACL grants the creator neither READ_CONTROL nor WRITE_DAC, which
/// locks the daemon out of its own desktop), and gives ALL RESTRICTED
/// APPLICATION PACKAGES (S-1-15-2-2) the rights Chrome's LPAC network service
/// exercises (#3126).
struct DesktopSecurity {
    attributes: SECURITY_ATTRIBUTES,
    descriptor: Vec<u8>,
}

const NT_AUTHORITY: SID_IDENTIFIER_AUTHORITY = SID_IDENTIFIER_AUTHORITY {
    Value: [0, 0, 0, 0, 0, 5],
};
const LPAC_AUTHORITY: SID_IDENTIFIER_AUTHORITY = SID_IDENTIFIER_AUTHORITY {
    Value: [0, 0, 0, 0, 0, 15],
};
/// SYSTEM (S-1-5-18), Administrators (S-1-5-32-544), LPAC (S-1-15-2-2).
const DESKTOP_ALL: u32 = 0x000F_03BF;
const EVERYONE_AUTHORITY: SID_IDENTIFIER_AUTHORITY = SID_IDENTIFIER_AUTHORITY {
    Value: [0, 0, 0, 0, 0, 1],
};
const DESKTOP_LPAC_ACCESS: u32 =
    DESKTOP_CREATEWINDOW | DESKTOP_READOBJECTS | DESKTOP_WRITEOBJECTS | READ_CONTROL;

impl DesktopSecurity {
    fn new() -> io::Result<Self> {
        // The DACL grants SYSTEM, Administrators and the creating user full
        // access (the default desktop DACL grants the creator neither
        // READ_CONTROL nor WRITE_DAC, which locks the daemon out of its own
        // desktop), and gives ALL RESTRICTED APPLICATION PACKAGES (S-1-15-2-2)
        // the rights Chrome's LPAC network service exercises (#3126). The
        // descriptor must be self-relative, so it is built through SDDL with
        // the runtime user SID rather than by hand.
        let user_sid = current_user_sid()?;
        let mut system_sid: *mut SID = null_mut();
        // SAFETY: On success the system owns each SID until FreeSid.
        check(unsafe {
            AllocateAndInitializeSid(
                &NT_AUTHORITY,
                1,
                18,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                &mut system_sid as *mut *mut SID as *mut *mut c_void,
            )
        })?;
        let system_sid = LpacSid(system_sid);
        let mut admins_sid: *mut SID = null_mut();
        check(unsafe {
            AllocateAndInitializeSid(
                &NT_AUTHORITY,
                2,
                32,
                544,
                0,
                0,
                0,
                0,
                0,
                0,
                &mut admins_sid as *mut *mut SID as *mut *mut c_void,
            )
        })?;
        let admins_sid = LpacSid(admins_sid);
        let mut lpac_sid: *mut SID = null_mut();
        check(unsafe {
            AllocateAndInitializeSid(
                &LPAC_AUTHORITY,
                2,
                2,
                2,
                0,
                0,
                0,
                0,
                0,
                0,
                &mut lpac_sid as *mut *mut SID as *mut *mut c_void,
            )
        })?;
        let lpac_sid = LpacSid(lpac_sid);

        let sid_bytes = |sid: *const SID| -> io::Result<Vec<u8>> {
            // SAFETY: Each SID was allocated above or came from the token.
            let length = unsafe { GetLengthSid(sid as *mut c_void) } as usize;
            Ok(unsafe { std::slice::from_raw_parts(sid as *const u8, length) }.to_vec())
        };
        let system_bytes = sid_bytes(system_sid.0)?;
        let admins_bytes = sid_bytes(admins_sid.0)?;
        let lpac_bytes = sid_bytes(lpac_sid.0)?;

        let ace_size = |sid_len: usize| 8 + sid_len;
        let acl_len = 8
            + ace_size(system_bytes.len())
            + ace_size(admins_bytes.len())
            + ace_size(user_sid.len())
            + ace_size(lpac_bytes.len());
        if acl_len > u16::MAX as usize {
            return Err(io::Error::other("Desktop DACL too large"));
        }
        let mut acl = vec![0u8; acl_len];
        // SAFETY: acl has acl_len bytes for InitializeAcl.
        check(unsafe {
            InitializeAcl(acl.as_mut_ptr() as *mut ACL, acl_len as u32, ACL_REVISION)
        })?;
        // SAFETY: acl is initialized with room for every ACE added below.
        check(unsafe {
            AddAccessAllowedAce(
                acl.as_mut_ptr() as *mut ACL,
                ACL_REVISION,
                DESKTOP_ALL,
                system_sid.0 as *mut c_void,
            )
        })?;
        check(unsafe {
            AddAccessAllowedAce(
                acl.as_mut_ptr() as *mut ACL,
                ACL_REVISION,
                DESKTOP_ALL,
                admins_sid.0 as *mut c_void,
            )
        })?;
        check(unsafe {
            AddAccessAllowedAce(
                acl.as_mut_ptr() as *mut ACL,
                ACL_REVISION,
                DESKTOP_ALL,
                user_sid.as_ptr() as *const SID as *mut c_void,
            )
        })?;
        check(unsafe {
            AddAccessAllowedAce(
                acl.as_mut_ptr() as *mut ACL,
                ACL_REVISION,
                DESKTOP_LPAC_ACCESS,
                lpac_sid.0 as *mut c_void,
            )
        })?;

        // A self-relative descriptor: owner (the token user), group (SYSTEM),
        // then the DACL. CreateDesktopW rejects absolute descriptors silently.
        const SE_SELF_RELATIVE: u16 = 0x8000;
        const SE_DACL_PRESENT: u16 = 0x0004;
        let owner_offset = 20usize;
        let group_offset = owner_offset + user_sid.len();
        let dacl_offset = group_offset + system_bytes.len();
        let total = dacl_offset + acl_len;
        let mut descriptor = vec![0u8; total];
        descriptor[0] = 1; // revision
        descriptor[2..4].copy_from_slice(&(SE_SELF_RELATIVE | SE_DACL_PRESENT).to_ne_bytes());
        descriptor[4..8].copy_from_slice(&(owner_offset as u32).to_ne_bytes());
        descriptor[8..12].copy_from_slice(&(group_offset as u32).to_ne_bytes());
        descriptor[12..16].copy_from_slice(&0u32.to_ne_bytes()); // no SACL
        descriptor[16..20].copy_from_slice(&(dacl_offset as u32).to_ne_bytes());
        descriptor[owner_offset..owner_offset + user_sid.len()].copy_from_slice(&user_sid);
        descriptor[group_offset..group_offset + system_bytes.len()].copy_from_slice(&system_bytes);
        descriptor[dacl_offset..dacl_offset + acl_len].copy_from_slice(&acl);

        let mut attributes: SECURITY_ATTRIBUTES = unsafe { std::mem::zeroed() };
        attributes.nLength = size_of_val(&attributes) as u32;
        attributes.lpSecurityDescriptor = descriptor.as_ptr() as *mut c_void;
        attributes.bInheritHandle = 0;
        Ok(Self {
            attributes,
            descriptor,
        })
    }

    fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: self.attributes.nLength,
            lpSecurityDescriptor: self.descriptor.as_ptr() as *mut c_void,
            bInheritHandle: self.attributes.bInheritHandle,
        }
    }
}

/// Returns the process token user's SID bytes, so the private desktop keeps
/// granting its creator access without depending on the (unreadable) default
/// desktop DACL.
fn current_user_sid() -> io::Result<Vec<u8>> {
    let mut token: HANDLE = 0;
    // SAFETY: token receives a valid handle closed by OwnedHandle below.
    check(unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) })?;
    // SAFETY: token is a valid process-token handle transferred to us.
    let token = unsafe { OwnedHandle::from_raw_handle(token as *mut c_void) };

    let mut len = 0u32;
    // SAFETY: Null buffer only queries the required size; the call returns
    // zero with ERROR_INSUFFICIENT_BUFFER and fills len.
    if unsafe { GetTokenInformation(raw(&token), TokenUser, null_mut(), 0, &mut len) } == 0
        && len == 0
    {
        return Err(io::Error::last_os_error());
    }
    let mut info = vec![0u8; len as usize];
    // SAFETY: info has the capacity returned by the size query.
    check(unsafe {
        GetTokenInformation(
            raw(&token),
            TokenUser,
            info.as_mut_ptr().cast(),
            len,
            &mut len,
        )
    })?;
    // TOKEN_USER = { SID_AND_ATTRIBUTES { Sid: PSID, u32 } }: the SID lives
    // out-of-line and the struct carries a pointer to it.
    let sid_pointer = unsafe { *(info.as_ptr() as *const *mut c_void) };
    if sid_pointer.is_null() {
        return Err(io::Error::other("TOKEN_USER carries no SID"));
    }
    // SAFETY: sid_pointer points at a valid SID inside the token buffer.
    let sid_len = unsafe { GetLengthSid(sid_pointer) } as usize;
    Ok(unsafe { std::slice::from_raw_parts(sid_pointer as *const u8, sid_len) }.to_vec())
}

/// Frees the system-allocated SID on drop.
struct LpacSid(*mut SID);

impl Drop for LpacSid {
    fn drop(&mut self) {
        // SAFETY: The SID was allocated by AllocateAndInitializeSid.
        unsafe { FreeSid(self.0 as *mut c_void) };
    }
}

/// Reads a desktop's self-relative security descriptor. Desktop DACLs are
/// tiny; a generous buffer avoids the size-query round trip whose success
/// semantics vary.
fn read_desktop_security(desktop: HANDLE) -> io::Result<Vec<u8>> {
    let mut security = vec![0u8; 512];
    let mut len = security.len() as u32;
    let read_result = unsafe {
        GetUserObjectSecurity(
            desktop,
            &DACL_SECURITY_INFORMATION as *const u32,
            security.as_mut_ptr().cast(),
            len,
            &mut len,
        )
    };
    check(read_result)?;
    security.truncate(len as usize);
    Ok(security)
}

fn check(result: i32) -> io::Result<()> {
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn raw(handle: &OwnedHandle) -> HANDLE {
    handle.as_raw_handle() as HANDLE
}

fn owned(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle == 0 {
        Err(io::Error::last_os_error())
    } else {
        // SAFETY: Called only for newly created, non-null handles.
        Ok(unsafe { OwnedHandle::from_raw_handle(handle as *mut c_void) })
    }
}

fn inheritable(handle: HANDLE) -> io::Result<OwnedHandle> {
    let mut duplicate = 0;
    // SAFETY: Duplicate into our process; ownership is transferred below.
    check(unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            handle,
            GetCurrentProcess(),
            &mut duplicate,
            0,
            1,
            DUPLICATE_SAME_ACCESS,
        )
    })?;
    owned(duplicate)
}

fn wide(value: &OsStr) -> io::Result<Vec<u16>> {
    let mut value: Vec<_> = value.encode_wide().collect();
    if value.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "NUL in Chrome argument",
        ));
    }
    value.push(0);
    Ok(value)
}

/// Quote a single argument for Chrome's Windows C runtime. Backslashes are
/// doubled only before a quote or the closing quote, preserving paths/JSON.
fn quoted(value: &OsStr) -> io::Result<Vec<u16>> {
    let value = wide(value)?;
    let mut output = vec![b'"' as u16];
    let mut slashes = 0;
    for &ch in &value[..value.len() - 1] {
        if ch == b'\\' as u16 {
            slashes += 1;
            continue;
        }
        output.extend(std::iter::repeat_n(b'\\' as u16, slashes));
        if ch == b'"' as u16 {
            output.extend(std::iter::repeat_n(b'\\' as u16, slashes + 1));
        }
        output.push(ch);
        slashes = 0;
    }
    output.extend(std::iter::repeat_n(b'\\' as u16, slashes * 2));
    output.push(b'"' as u16);
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::EnvGuard;
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Security::{
        AclSizeInformation, GetAclInformation, GetSecurityDescriptorDacl, GetUserObjectSecurity,
        ACL, ACL_SIZE_INFORMATION, DACL_SECURITY_INFORMATION, SECURITY_DESCRIPTOR, SID,
    };
    use windows_sys::Win32::System::StationsAndDesktops::{
        GetThreadDesktop, GetUserObjectInformationW, OpenDesktopW, UOI_NAME,
    };
    use windows_sys::Win32::System::SystemServices::ACCESS_ALLOWED_ACE_TYPE;
    use windows_sys::Win32::System::Threading::{
        GetCurrentThreadId, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    };

    const TEST_DIR: &str = "AGENT_BROWSER_TEST_WINDOWS_PROCESS_DIR";

    fn helper_args(name: &str) -> Vec<String> {
        vec![
            "--exact".into(),
            format!("native::cdp::windows_process::tests::{name}"),
            "--ignored".into(),
            "--nocapture".into(),
        ]
    }

    fn test_dir() -> std::path::PathBuf {
        std::env::var_os(TEST_DIR)
            .expect("internal helper environment")
            .into()
    }

    fn desktop_name() -> String {
        let mut name = [0u16; 256];
        let mut needed = 0;
        // SAFETY: The returned desktop handle is borrowed, not closed here.
        check(unsafe {
            GetUserObjectInformationW(
                GetThreadDesktop(GetCurrentThreadId()),
                UOI_NAME,
                name.as_mut_ptr().cast(),
                size_of_val(&name) as u32,
                &mut needed,
            )
        })
        .unwrap();
        String::from_utf16_lossy(&name[..name.iter().position(|&ch| ch == 0).unwrap()])
    }

    fn wait_for_file(path: &Path) -> String {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Ok(text) = std::fs::read_to_string(path) {
                if !text.is_empty() {
                    return text;
                }
            }
            assert!(
                Instant::now() < deadline,
                "Timed out waiting for {}",
                path.display()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn process(pid: u32) -> OwnedHandle {
        owned(unsafe {
            OpenProcess(
                PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                0,
                pid,
            )
        })
        .unwrap()
    }

    fn assert_exited(handle: &OwnedHandle) {
        assert_eq!(
            unsafe { WaitForSingleObject(raw(handle), 5000) },
            WAIT_OBJECT_0
        );
    }

    #[test]
    #[ignore = "internal subprocess helper"]
    fn leaf_helper() {
        std::fs::write(test_dir().join("leaf.pid"), std::process::id().to_string()).unwrap();
        // Bound helper lifetime even if the parent test panics.
        std::thread::sleep(Duration::from_secs(30));
    }

    #[test]
    #[ignore = "internal subprocess helper"]
    fn tree_helper() {
        std::fs::write(test_dir().join("desktop.txt"), desktop_name()).unwrap();
        let mut leaf = Command::new(std::env::current_exe().unwrap())
            .args(helper_args("leaf_helper"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        wait_for_file(&test_dir().join("leaf.pid"));
        eprintln!("tree ready");
        if test_dir().join("exit-parent").exists() {
            return;
        }
        leaf.wait().unwrap();
    }

    #[test]
    #[ignore = "internal subprocess helper"]
    fn owner_helper() {
        let mut child = Child::spawn(
            &std::env::current_exe().unwrap(),
            &helper_args("tree_helper"),
            true,
        )
        .unwrap();
        std::fs::write(test_dir().join("root.pid"), child.id().to_string()).unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn private_desktop_and_tree_cleanup() {
        let guard = EnvGuard::new(&[TEST_DIR]);
        for headless in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            guard.set(TEST_DIR, dir.path().to_str().unwrap());
            let mut child = Child::spawn(
                &std::env::current_exe().unwrap(),
                &helper_args("tree_helper"),
                headless,
            )
            .unwrap();
            let actual_desktop = wait_for_file(&dir.path().join("desktop.txt"));
            if headless {
                assert!(actual_desktop.starts_with("agent-browser-"));
                assert_ne!(actual_desktop, desktop_name());
            } else {
                assert_eq!(actual_desktop, desktop_name());
            }
            let leaf_pid: u32 = wait_for_file(&dir.path().join("leaf.pid")).parse().unwrap();
            let leaf = process(leaf_pid);
            let root = process(child.id());
            assert!(child.try_wait().unwrap().is_none());
            let mut stderr = child.stderr.take().unwrap();
            drop(child);
            assert_exited(&root);
            assert_exited(&leaf);
            let mut output = String::new();
            stderr.read_to_string(&mut output).unwrap();
        }
    }

    #[test]
    fn cleanup_includes_descendants_after_browser_exits() {
        let guard = EnvGuard::new(&[TEST_DIR]);
        let dir = tempfile::tempdir().unwrap();
        guard.set(TEST_DIR, dir.path().to_str().unwrap());
        std::fs::write(dir.path().join("exit-parent"), "1").unwrap();
        let mut child = Child::spawn(
            &std::env::current_exe().unwrap(),
            &helper_args("tree_helper"),
            false,
        )
        .unwrap();
        let leaf_pid: u32 = wait_for_file(&dir.path().join("leaf.pid")).parse().unwrap();
        let leaf = process(leaf_pid);
        assert!(child.wait().unwrap().success());
        assert_eq!(unsafe { WaitForSingleObject(raw(&leaf), 0) }, WAIT_TIMEOUT);
        drop(child);
        assert_exited(&leaf);
    }

    #[test]
    fn killing_owner_reaps_tree_without_touching_unrelated_process() {
        let dir = tempfile::tempdir().unwrap();
        let other_dir = tempfile::tempdir().unwrap();
        let mut other = Command::new(std::env::current_exe().unwrap())
            .args(helper_args("leaf_helper"))
            .env(TEST_DIR, other_dir.path())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut owner = Command::new(std::env::current_exe().unwrap())
            .args(helper_args("owner_helper"))
            .env(TEST_DIR, dir.path())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let root_pid: u32 = wait_for_file(&dir.path().join("root.pid")).parse().unwrap();
        let root = process(root_pid);
        let leaf_pid: u32 = wait_for_file(&dir.path().join("leaf.pid")).parse().unwrap();
        let leaf = process(leaf_pid);
        owner.kill().unwrap();
        owner.wait().unwrap();
        assert_exited(&root);
        assert_exited(&leaf);
        assert!(other.try_wait().unwrap().is_none());
        other.kill().unwrap();
        other.wait().unwrap();
    }

    #[test]
    fn quotes_preserve_paths_quotes_and_empty_arguments() {
        for (input, expected) in [
            ("", "\"\""),
            ("plain", "\"plain\""),
            (
                r"C:\profile with spaces\",
                "\"C:\\profile with spaces\\\\\"",
            ),
            ("a\"b", "\"a\\\"b\""),
            ("a\\\"b", "\"a\\\\\\\"b\""),
            ("你好", "\"你好\""),
        ] {
            assert_eq!(
                String::from_utf16(&quoted(OsStr::new(input)).unwrap()).unwrap(),
                expected
            );
        }
        assert!(quoted(OsStr::new("a\0b")).is_err());
    }

    #[test]
    fn missing_executable_fails_without_starting_process() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Child::spawn(&dir.path().join("missing.exe"), &[], true).is_err());
    }

    /// Chrome's LPAC network service (ALL RESTRICTED APPLICATION PACKAGES,
    /// S-1-15-2-2) must be able to use the private desktop; the default DACL
    /// leaves that group out and the network service then crashes at every
    /// launch (#3126).
    #[test]
    fn desktop_security_grants_all_restricted_application_packages() -> io::Result<()> {
        let name = format!("agent-browser-test-{}", uuid::Uuid::new_v4());
        let mut wide_name: Vec<u16> = name.encode_utf16().collect();
        wide_name.push(0);

        let security = DesktopSecurity::new().unwrap();
        let attributes = security.attributes();
        // SAFETY: The unique name and security descriptor stay alive through
        // the call.
        let desktop = owned(unsafe {
            CreateDesktopW(
                wide_name.as_ptr(),
                null(),
                null(),
                0,
                DESKTOP_CREATEWINDOW | DESKTOP_READOBJECTS | DESKTOP_WRITEOBJECTS | READ_CONTROL,
                &attributes,
            )
        })
        .expect("the desktop must be creatable");

        {
            let dacl_off =
                u32::from_ne_bytes(security.descriptor[16..20].try_into().unwrap()) as usize;
            let ace_count = u16::from_ne_bytes(
                security.descriptor[dacl_off + 4..dacl_off + 6]
                    .try_into()
                    .unwrap(),
            ) as usize;
            let mut p = dacl_off + 8;
            for i in 0..ace_count {
                let t = security.descriptor[p];
                let m = u32::from_ne_bytes(security.descriptor[p + 4..p + 8].try_into().unwrap());
                let s = u16::from_ne_bytes(security.descriptor[p + 2..p + 4].try_into().unwrap())
                    as usize;
                p += s;
            }
        }
        let mut security_bytes = vec![0u8; 512];
        let mut qlen = 512u32;
        let r = unsafe {
            GetUserObjectSecurity(
                raw(&desktop),
                &DACL_SECURITY_INFORMATION as *const u32,
                security_bytes.as_mut_ptr().cast(),
                qlen,
                &mut qlen,
            )
        };
        security_bytes.truncate(qlen.min(512) as usize);
        let lpac_ace = dacl_ace_mask_for_sid(&security_bytes, &[2, 2]);
        assert!(
            lpac_ace.is_some(),
            "the private desktop DACL must contain an ACE for ALL RESTRICTED APPLICATION PACKAGES"
        );

        // The daemon's own user must keep using the desktop it created.
        // SAFETY: The name matches the desktop created above.
        let reopened = owned(unsafe {
            OpenDesktopW(
                wide_name.as_ptr(),
                0,
                0,
                DESKTOP_READOBJECTS | DESKTOP_WRITEOBJECTS | DESKTOP_CREATEWINDOW,
            )
        })
        .expect("the daemon user must keep opening its private desktop");
        // The reopened desktop handle is a desktop, not a process handle, so
        // closing it through OwnedHandle's CloseHandle would be wrong; the
        // test process exits and releases it instead.
        std::mem::forget(reopened);
        Ok(())
    }

    /// Returns the access mask of the first allow ACE whose SID has the given
    /// sub-authorities (after identifier authority 15), if any.
    fn dacl_ace_mask_for_sid(security_descriptor: &[u8], sub_authorities: &[u64]) -> Option<u32> {
        let descriptor = security_descriptor.as_ptr() as *const SECURITY_DESCRIPTOR;
        let mut dacl_present = 0;
        let mut dacl: *mut ACL = null_mut();
        let mut defaulted = 0;
        // SAFETY: descriptor is the valid security descriptor copied above.
        if unsafe {
            GetSecurityDescriptorDacl(
                descriptor as *const SECURITY_DESCRIPTOR as *mut c_void,
                &mut dacl_present,
                &mut dacl,
                &mut defaulted,
            )
        } == 0
        {
            return None;
        }
        if dacl_present == 0 || dacl.is_null() {
            return None;
        }
        let mut size: ACL_SIZE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: dacl is a valid ACL from the descriptor.
        if unsafe {
            GetAclInformation(
                dacl.cast(),
                &mut size as *mut ACL_SIZE_INFORMATION as *mut c_void,
                size_of_val(&size) as u32,
                AclSizeInformation,
            )
        } == 0
        {
            return None;
        }
        let mut ace = unsafe { (dacl as *const u8).add(size_of::<ACL>()) };
        for _ in 0..size.AceCount {
            // SAFETY: ACE headers are contiguous within the ACL buffer.
            let ace_type = unsafe { *ace };
            let ace_size = unsafe { *(ace.add(2) as *const u16) } as usize;
            if ace_type as u32 == ACCESS_ALLOWED_ACE_TYPE {
                let mask = unsafe { *(ace.add(4) as *const u32) };
                let sid = unsafe { ace.add(8) as *const SID };
                // SAFETY: SID lives inside the ACE buffer of this size.
                let (revision, count) = unsafe { ((*sid).Revision, (*sid).SubAuthorityCount) };
                if revision == 1 && count as usize == sub_authorities.len() {
                    // SubAuthority is declared [u32; 1]; read the tail inline.
                    let subs = unsafe {
                        std::slice::from_raw_parts((*sid).SubAuthority.as_ptr(), count as usize)
                    };
                    if subs
                        .iter()
                        .enumerate()
                        .all(|(index, value)| *value as u64 == sub_authorities[index])
                    {
                        return Some(mask);
                    }
                }
            }
            ace = unsafe { ace.add(ace_size) };
        }
        None
    }
}

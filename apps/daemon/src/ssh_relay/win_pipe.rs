//! Windows endpoint of the aggregating SSH agent: a per-user, per-daemon Named Pipe guarded by an
//! explicit owner-only DACL. It never reuses `openssh-ssh-agent` and never relies on the default
//! pipe ACL (which also grants Everyone / Anonymous read access).

use std::ffi::c_void;
use std::io;
use std::path::Path;
use std::sync::OnceLock;

use sha2::{Digest, Sha256};
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
    TokenUser,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

pub const PIPE_PREFIX: &str = r"\\.\pipe\tmate-ssh-agent-";

/// String SID of the user the daemon runs as (`S-1-5-21-…`), cached for the process lifetime.
pub fn current_user_sid() -> io::Result<String> {
    static SID: OnceLock<Option<String>> = OnceLock::new();
    SID.get_or_init(|| query_user_sid().ok())
        .clone()
        .ok_or_else(|| io::Error::other("cannot resolve the current user SID"))
}

/// `\\.\pipe\tmate-ssh-agent-<hash(user SID, data dir)>`: the stable per-user, per-instance
/// base (sandboxes use their own data dir). Never listened on itself; every activation appends a
/// random suffix ([`activation_pipe_name`]).
pub fn pipe_name(data_dir: &Path) -> String {
    let sid = current_user_sid().unwrap_or_default();
    let mut h = Sha256::new();
    h.update(sid.as_bytes());
    h.update([0]);
    h.update(data_dir.to_string_lossy().to_lowercase().as_bytes());
    let digest = hex::encode(h.finalize());
    format!("{PIPE_PREFIX}{}", &digest[..24])
}

/// `<base>-<96 random bits>`: a fresh name for every activation, so names cannot be guessed ahead
/// of time and never collide across activations (a later activation never reopens an older
/// name). Security boundary: other users and remote clients are kept out by the owner-SID DACL and
/// `PIPE_REJECT_REMOTE_CLIENTS`, not by the name. Windows cannot stop a malicious process of the
/// *same* user from re-creating an exact released name (the same threat model as a same-UID
/// process re-binding an unlinked Unix socket; such a process already has equivalent local
/// access); shells drop old names when the relay is switched off or the daemon restarts.
pub fn activation_pipe_name(base: &str) -> String {
    let a = tmate_domain::new_id("g");
    let b = tmate_domain::new_id("g");
    format!("{base}-{}{}", &a[2..], &b[2..])
}

/// Owner + protected DACL with a single allow ACE for `sid` (no inherited, Everyone, Anonymous,
/// or Administrators entries).
pub fn owner_only_sddl(sid: &str) -> String {
    format!("O:{sid}D:P(A;;GA;;;{sid})")
}

struct TokenHandle(HANDLE);

impl Drop for TokenHandle {
    fn drop(&mut self) {
        // SAFETY: the handle came from a successful `OpenProcessToken` and is closed once.
        unsafe { CloseHandle(self.0) };
    }
}

/// # Safety
/// `p` must be null or point at a NUL-terminated UTF-16 string.
unsafe fn wide_to_string(p: *const u16) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    // SAFETY: caller guarantees NUL termination.
    unsafe {
        while *p.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
    }
}

fn query_user_sid() -> io::Result<String> {
    // SAFETY: plain Win32 calls on the current process token; every out-pointer is valid for
    // the duration of the call and every allocation is released below.
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = TokenHandle(token);
        let mut len = 0u32;
        GetTokenInformation(token.0, TokenUser, std::ptr::null_mut(), 0, &mut len);
        if len == 0 {
            return Err(io::Error::last_os_error());
        }
        // u64 backing keeps the TOKEN_USER header pointer-aligned.
        let mut buf = vec![0u64; (len as usize).div_ceil(8)];
        if GetTokenInformation(token.0, TokenUser, buf.as_mut_ptr().cast(), len, &mut len) == 0 {
            return Err(io::Error::last_os_error());
        }
        let user = &*(buf.as_ptr() as *const TOKEN_USER);
        let mut s: *mut u16 = std::ptr::null_mut();
        if ConvertSidToStringSidW(user.User.Sid, &mut s) == 0 {
            return Err(io::Error::last_os_error());
        }
        let out = wide_to_string(s);
        LocalFree(s.cast());
        Ok(out)
    }
}

/// Whether a server currently owns the pipe name, without connecting to (and thereby consuming)
/// one of its instances. A pipe whose instances are all busy still counts as present.
pub fn pipe_exists(path: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{ERROR_SEM_TIMEOUT, GetLastError};
    use windows_sys::Win32::System::Pipes::WaitNamedPipeW;
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `wide` is NUL-terminated and outlives the call.
    unsafe { WaitNamedPipeW(wide.as_ptr(), 1) != 0 || GetLastError() == ERROR_SEM_TIMEOUT }
}

/// Self-relative owner-only security descriptor, reused for every pipe instance.
pub struct OwnerOnlyPipe {
    name: String,
    sd: PSECURITY_DESCRIPTOR,
    max_instances: usize,
}

// SAFETY: `sd` is an immutable, self-relative descriptor owned by this value (LocalAlloc'd);
// Win32 only reads it while creating a pipe instance.
unsafe impl Send for OwnerOnlyPipe {}
unsafe impl Sync for OwnerOnlyPipe {}

impl OwnerOnlyPipe {
    pub fn new(name: String, max_instances: usize) -> io::Result<Self> {
        let sid = current_user_sid()?;
        let wide: Vec<u16> = owner_only_sddl(&sid)
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: `wide` is NUL-terminated; `sd` receives a LocalAlloc'd descriptor freed in Drop.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            name,
            sd,
            max_instances: max_instances.clamp(1, 254),
        })
    }

    /// Create one server instance. `first` fails if anyone (any user) already owns the name, so
    /// a squatter can never sit in front of the relay; local-only (`PIPE_REJECT_REMOTE_CLIENTS`).
    pub fn create(&self, first: bool) -> io::Result<NamedPipeServer> {
        let mut attrs = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.sd,
            bInheritHandle: 0,
        };
        // SAFETY: `attrs` and the descriptor it points at outlive the call.
        unsafe {
            ServerOptions::new()
                .first_pipe_instance(first)
                .reject_remote_clients(true)
                .max_instances(self.max_instances)
                .create_with_security_attributes_raw(
                    &self.name,
                    (&mut attrs as *mut SECURITY_ATTRIBUTES).cast::<c_void>(),
                )
        }
    }
}

impl Drop for OwnerOnlyPipe {
    fn drop(&mut self) {
        // SAFETY: `sd` was allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
        unsafe { LocalFree(self.sd.cast()) };
    }
}

#[cfg(test)]
pub(crate) fn handle_owner_and_dacl_sddl(handle: HANDLE) -> io::Result<String> {
    use windows_sys::Win32::Security::Authorization::{
        ConvertSecurityDescriptorToStringSecurityDescriptorW, GetSecurityInfo, SE_KERNEL_OBJECT,
    };
    use windows_sys::Win32::Security::{DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION};
    let info = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
    // SAFETY: out-pointers are valid; both allocations are released with LocalFree.
    unsafe {
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        let rc = GetSecurityInfo(
            handle,
            SE_KERNEL_OBJECT,
            info,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut sd,
        );
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc as i32));
        }
        let mut s: *mut u16 = std::ptr::null_mut();
        let ok = ConvertSecurityDescriptorToStringSecurityDescriptorW(
            sd,
            SDDL_REVISION_1,
            info,
            &mut s,
            std::ptr::null_mut(),
        );
        LocalFree(sd.cast());
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let out = wide_to_string(s);
        LocalFree(s.cast());
        Ok(out)
    }
}

/// How Windows spells `sid` inside SDDL output: well-known SIDs are abbreviated (the built-in
/// Administrator `S-1-5-21-…-500`, which GitHub's Windows runners run as, becomes `LA`).
/// Obtained by round-tripping `O:<sid>` through Windows itself, so tests compare exactly.
#[cfg(test)]
pub(crate) fn sddl_sid_token(sid: &str) -> io::Result<String> {
    use windows_sys::Win32::Security::Authorization::ConvertSecurityDescriptorToStringSecurityDescriptorW;
    use windows_sys::Win32::Security::OWNER_SECURITY_INFORMATION;
    let wide: Vec<u16> = format!("O:{sid}")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `wide` is NUL-terminated; both allocations are released with LocalFree.
    unsafe {
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            wide.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            std::ptr::null_mut(),
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let mut s: *mut u16 = std::ptr::null_mut();
        let ok = ConvertSecurityDescriptorToStringSecurityDescriptorW(
            sd,
            SDDL_REVISION_1,
            OWNER_SECURITY_INFORMATION,
            &mut s,
            std::ptr::null_mut(),
        );
        LocalFree(sd.cast());
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let out = wide_to_string(s);
        LocalFree(s.cast());
        out.strip_prefix("O:")
            .map(str::to_string)
            .ok_or_else(|| io::Error::other(format!("unexpected owner SDDL {out}")))
    }
}

#[cfg(test)]
mod tests {
    use std::os::windows::io::AsRawHandle;

    use super::*;

    fn unique_name() -> String {
        format!("{PIPE_PREFIX}test-{}", tmate_domain::new_id("p"))
    }

    #[tokio::test]
    async fn pipe_exists_tracks_the_server_without_consuming_an_instance() {
        let name = unique_name();
        assert!(!pipe_exists(Path::new(&name)));
        let pipe = OwnerOnlyPipe::new(name.clone(), 1).unwrap();
        let server = pipe.create(true).unwrap();
        assert!(pipe_exists(Path::new(&name)));
        // Probing did not connect: the single instance is still free for a real client.
        let _client = tokio::net::windows::named_pipe::ClientOptions::new()
            .open(&name)
            .unwrap();
        server.connect().await.unwrap();
        assert!(pipe_exists(Path::new(&name)), "busy pipe is still present");
        drop(server);
        drop(_client);
        // mio releases pipe handles once pending overlapped I/O completes, so allow a moment.
        let mut gone = false;
        for _ in 0..40 {
            if !pipe_exists(Path::new(&name)) {
                gone = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(gone, "pipe disappears with its last instance");
    }

    #[tokio::test]
    async fn pipe_carries_an_owner_only_protected_dacl() {
        let sid = current_user_sid().unwrap();
        assert!(sid.starts_with("S-1-5-"), "{sid}");
        let name = unique_name();
        let pipe = OwnerOnlyPipe::new(name.clone(), 4).unwrap();
        let server = pipe.create(true).unwrap();
        let client = tokio::net::windows::named_pipe::ClientOptions::new()
            .open(&name)
            .unwrap();
        server.connect().await.unwrap();
        let sddl = handle_owner_and_dacl_sddl(client.as_raw_handle() as HANDLE).unwrap();
        // GENERIC_ALL is stored as FILE_ALL_ACCESS ("FA") on the pipe object.
        let tok = sddl_sid_token(&sid).unwrap();
        assert_eq!(sddl, format!("O:{tok}D:P(A;;FA;;;{tok})"));
        assert_eq!(sddl.matches('(').count(), 1, "exactly one ACE: {sddl}");
    }

    /// GitHub's Windows runners run as the built-in Administrator (RID 500), which SDDL
    /// abbreviates to `LA`; ordinary users keep their full string SID.
    #[test]
    fn sddl_sid_token_uses_windows_abbreviations() {
        let admin = "S-1-5-21-1111111111-2222222222-3333333333-500";
        let user = "S-1-5-21-1111111111-2222222222-3333333333-1001";
        // A foreign domain's RID 500 is only abbreviated for the local machine's domain.
        let t = sddl_sid_token(admin).unwrap();
        assert!(t == "LA" || t == admin, "{t}");
        assert_eq!(sddl_sid_token(user).unwrap(), user);
        assert_eq!(sddl_sid_token("S-1-5-18").unwrap(), "SY");
        let me = current_user_sid().unwrap();
        let mine = sddl_sid_token(&me).unwrap();
        assert!(mine == me || mine.len() == 2, "{me} -> {mine}");
    }

    #[tokio::test]
    async fn first_instance_refuses_a_name_someone_already_owns() {
        let name = unique_name();
        let _squatter = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&name)
            .unwrap();
        let pipe = OwnerOnlyPipe::new(name, 4).unwrap();
        assert!(
            pipe.create(true).is_err(),
            "must never join a squatted name"
        );
    }

    #[test]
    fn pipe_name_is_per_instance_and_never_the_openssh_agent() {
        let a = pipe_name(Path::new(r"C:\data\a"));
        let b = pipe_name(Path::new(r"C:\data\b"));
        assert!(a.starts_with(PIPE_PREFIX));
        assert_ne!(a, b);
        assert_eq!(a, pipe_name(Path::new(r"C:\DATA\A")));
        assert_ne!(a, super::super::agent::WINDOWS_AGENT_PIPE);
    }
}

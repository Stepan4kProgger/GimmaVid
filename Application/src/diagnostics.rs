//! Startup process-context diagnostics (moved out of `main.rs`, Area 6 of
//! OPTIMIZATION_PLAN.md). Logs the integrity level, elevation flag, session,
//! parent process, exe path, cwd and command line to the in-memory log
//! (visible in Advanced settings → "Log"). Pure move from `main.rs` plus the
//! bounds-checked SID read (see `sid_integrity_rid`).

/// Minimum SID size: header = revision (1 byte) + sub-authority count
/// (1 byte) + identifier authority (6 bytes) = 8 bytes. Every valid SID
/// pointed at by a kernel-returned token has at least this many bytes.
const SID_HEADER_LEN: usize = 8;

/// Parse the integrity RID (the LAST sub-authority) out of raw SID bytes.
///
/// SID layout: byte 0 = revision, byte 1 = sub-authority count,
/// bytes 2..8 = identifier authority, then `count` sub-authorities of
/// 4 bytes each; the last one is the integrity RID.
///
/// Pure and testable without a live process: the FFI caller passes a slice
/// whose length was already validated against the count read from the
/// header. Returns `None` on malformed data (buffer shorter than the SID
/// header, or zero sub-authorities) instead of reading out of bounds.
fn sid_integrity_rid(sid: &[u8]) -> Option<u32> {
    if sid.len() < SID_HEADER_LEN {
        return None;
    }
    let count = sid[1] as usize;
    if count == 0 {
        // No sub-authorities → no integrity RID. (The pre-bounds-check code
        // read the identifier-authority bytes here; that only happened on
        // malformed token data, which now falls back to "?" instead.)
        return None;
    }
    let needed = SID_HEADER_LEN + count * 4;
    if sid.len() < needed {
        return None;
    }
    let start = SID_HEADER_LEN + (count - 1) * 4;
    Some(u32::from_ne_bytes(sid[start..start + 4].try_into().ok()?))
}

/// Human-readable integrity label, identical strings to the original
/// `log_process_context` match (kept in one place so the tests can pin it).
fn integrity_label(rid: u32) -> String {
    match rid {
        4096 => "4096 (низкий)".to_string(),
        8192 => "8192 (средний)".to_string(),
        _ => rid.to_string(),
    }
}

/// Diagnostics for the "open folder" investigation: log the process context
/// at startup. A restricted context (e.g. low integrity level) explains
/// ShellExecuteW error 5 and child-process failures such as 0xc0000142;
/// these lines show which context the app actually runs in.
pub fn log_process_context() {
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn OpenProcessToken(proc: isize, access: u32, token: *mut isize) -> i32;
        fn GetTokenInformation(
            token: isize,
            class: u32,
            info: *mut u8,
            len: u32,
            ret: *mut u32,
        ) -> i32;
        fn CloseHandle(h: isize) -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> isize;
        fn GetCurrentProcessId() -> u32;
        fn ProcessIdToSessionId(pid: u32, session: *mut u32) -> i32;
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> isize;
        fn QueryFullProcessImageNameW(
            proc: isize,
            flags: u32,
            name: *mut u16,
            size: *mut u32,
        ) -> i32;
        fn GetCommandLineW() -> *const u16;
        fn GetLastError() -> u32;
    }
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtQueryInformationProcess(
            proc: isize,
            class: u32,
            info: *mut u8,
            len: u32,
            ret: *mut u32,
        ) -> i32;
    }
    #[link(name = "shell32")]
    unsafe extern "system" {
        fn IsUserAnAdmin() -> i32;
    }

    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_INTEGRITY_LEVEL: u32 = 25; // TokenIntegrityLevel

    // TOKEN_MANDATORY_LABEL = { SID_AND_ATTRIBUTES label; }, where label.pSid
    // points at a SID whose last sub-authority is the integrity RID.
    let mut buf = [0u8; 64];
    let mut ret = 0u32;
    let mut integrity = String::from("?");
    unsafe {
        let mut token: isize = 0;
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) != 0
            && GetTokenInformation(
                token,
                TOKEN_INTEGRITY_LEVEL,
                buf.as_mut_ptr(),
                buf.len() as u32,
                &mut ret,
            ) != 0
        {
            let sid_ptr = isize::from_ne_bytes(buf[0..8].try_into().unwrap());
            if sid_ptr != 0 {
                // Bounds-checked SID read: first the fixed 8-byte header
                // (always present for a valid kernel-returned SID), then the
                // sub-authority count from the header, and only then the full
                // slice of the validated length. A pathological count can no
                // longer produce an out-of-bounds slice – `sid_integrity_rid`
                // re-checks everything and malformed data falls back to "?".
                let header = std::slice::from_raw_parts(sid_ptr as *const u8, SID_HEADER_LEN);
                let count = header[1] as usize;
                if count >= 1 {
                    let len = SID_HEADER_LEN + count * 4;
                    let sid = std::slice::from_raw_parts(sid_ptr as *const u8, len);
                    if let Some(rid) = sid_integrity_rid(sid) {
                        integrity = integrity_label(rid);
                    }
                }
            }
        }
        CloseHandle(token);
    }

    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "?".into());
    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "?".into());
    // The command line shows how this process was started: a plain double-click
    // yields just the exe path, while a wrapper/launcher leaves its arguments.
    let cmdline = {
        unsafe {
            let p = GetCommandLineW();
            if p.is_null() {
                "?".to_string()
            } else {
                let mut len = 0usize;
                while *p.add(len) != 0 {
                    len += 1;
                }
                String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
            }
        }
    };
    let mut session = 0u32;
    // Parent process: a low integrity level on a double-clicked app means
    // something launched it from a restricted context – the parent's PID and
    // image path identify that launcher.
    let mut parent = String::from("?");
    unsafe {
        let mut pbi = [0u8; 48];
        let mut pret = 0u32;
        // Plan item B19: NtQueryInformationProcess accepts the
        // current-process pseudo-handle – the OpenProcess(GetCurrentProcessId())
        // round-trip was an extra call that could fail for no reason (and
        // leaked its handle on the success path).
        let h = GetCurrentProcess();
        if NtQueryInformationProcess(h, 0, pbi.as_mut_ptr(), 48, &mut pret) == 0 {
            // PROCESS_BASIC_INFORMATION (x64): Reserved1(0,4)+pad,
            // PebBaseAddress(8), AffinityMask(16), BasePriority(24,4)+pad,
            // UniqueProcessId(32), InheritedFromUniqueProcessId(40).
            let parent_pid = u64::from_ne_bytes(pbi[40..48].try_into().unwrap()) as u32;
            let ph = OpenProcess(0x1000, 0, parent_pid);
            if ph != 0 {
                let mut name = [0u16; 260];
                let mut len = 260u32;
                if QueryFullProcessImageNameW(ph, 0, name.as_mut_ptr(), &mut len) != 0 {
                    parent = format!(
                        "{} (pid={parent_pid})",
                        String::from_utf16_lossy(&name[..len as usize])
                    );
                } else {
                    parent = format!("pid={parent_pid} (путь недоступен)");
                }
                CloseHandle(ph);
            } else {
                // Plan item B19: a failed OpenProcess does NOT prove the
                // parent is gone – access can be denied too (the old
                // wording «процесс уже закрыт» misled on every error).
                // Report the raw error code instead of guessing.
                let err = GetLastError();
                parent = format!("pid={parent_pid} (открыть процесс не удалось, код {err})");
            }
        }
    }
    unsafe {
        ProcessIdToSessionId(GetCurrentProcessId(), &mut session);
    }
    let admin = unsafe { IsUserAnAdmin() != 0 };

    crate::logging::note(format!(
        "контекст процесса: integrity={integrity}, elevated={admin}, session={session}, parent={parent}, exe={exe}, cwd={cwd}"
    ));
    crate::logging::note(format!("командная строка: {cmdline}"));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a raw SID: header (revision, sub-authority count, 6-byte
    /// identifier authority) followed by `count` little-endian sub-authorities.
    fn make_sid(revision: u8, authority: [u8; 6], subs: &[u32]) -> Vec<u8> {
        let mut v = Vec::with_capacity(SID_HEADER_LEN + subs.len() * 4);
        v.push(revision);
        v.push(subs.len() as u8);
        v.extend_from_slice(&authority);
        for s in subs {
            v.extend_from_slice(&s.to_ne_bytes());
        }
        v
    }

    const SECURITY_AUTHORITY: [u8; 6] = [0, 0, 0, 0, 0, 16]; // S-1-16

    #[test]
    fn sid_rid_low_integrity() {
        // S-1-16-4096 (Low mandatory label).
        let sid = make_sid(1, SECURITY_AUTHORITY, &[4096]);
        assert_eq!(sid_integrity_rid(&sid), Some(4096));
    }

    #[test]
    fn sid_rid_medium_integrity() {
        // S-1-16-8192 (Medium mandatory label).
        let sid = make_sid(1, SECURITY_AUTHORITY, &[8192]);
        assert_eq!(sid_integrity_rid(&sid), Some(8192));
    }

    #[test]
    fn sid_rid_takes_the_last_subauthority() {
        // Multiple sub-authorities: the integrity RID is the LAST one.
        let sid = make_sid(1, SECURITY_AUTHORITY, &[1, 2, 8192]);
        assert_eq!(sid_integrity_rid(&sid), Some(8192));
    }

    #[test]
    fn sid_rid_too_short_for_header() {
        // Fewer than 8 bytes – malformed, no read.
        assert_eq!(sid_integrity_rid(&[0, 1, 0, 0]), None);
        assert_eq!(sid_integrity_rid(&[]), None);
    }

    #[test]
    fn sid_rid_zero_subauthority_count() {
        // Valid-length header but count = 0: no RID to read (the old
        // unchecked code read identifier-authority bytes here).
        let sid = make_sid(1, SECURITY_AUTHORITY, &[]);
        assert_eq!(sid_integrity_rid(&sid), None);
    }

    #[test]
    fn sid_rid_truncated_subauthorities() {
        // Header claims 2 sub-authorities but the buffer holds only one.
        let mut sid = make_sid(1, SECURITY_AUTHORITY, &[8192]);
        sid[1] = 2; // corrupt the count
        assert_eq!(sid_integrity_rid(&sid), None);
    }

    #[test]
    fn integrity_labels_match_log_strings() {
        assert_eq!(integrity_label(4096), "4096 (низкий)");
        assert_eq!(integrity_label(8192), "8192 (средний)");
        assert_eq!(integrity_label(12288), "12288");
    }
}

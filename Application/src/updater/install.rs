use anyhow::{Context, Result};
use std::path::Path;

/// Install a downloaded update over an existing file. Used for yt-dlp.exe
/// and qjs.exe only – the running gimma-vid.exe is replaced through
/// `self_replace.rs` (a running image cannot be overwritten on Windows).
pub fn install(src_tmp: &Path, dest: &Path) -> Result<()> {
    replace(src_tmp, dest).with_context(|| format!("Установка {}", dest.display()))?;
    tracing::info!("installed {}", dest.display());
    Ok(())
}

fn replace(src: &Path, dest: &Path) -> Result<()> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::rename(src, dest) {
        Ok(()) => Ok(()),
        // The target is busy (antivirus / a reader holds a handle):
        // 5 = ERROR_ACCESS_DENIED, 32 = ERROR_SHARING_VIOLATION. MEASURED
        // by the F4 probe: rename against a held file returns 5 under
        // EVERY share mask of the holder (32 comes only from the copy
        // attempt itself), so the fallback must cover both codes. Copy
        // succeeds when the holder shares WRITE – the common case.
        Err(e) if matches!(e.raw_os_error(), Some(5) | Some(32)) => {
            std::fs::copy(src, dest)?;
            let _ = std::fs::remove_file(src);
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "gimma-install-test-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            name
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The rename branch: dest is free (and its parent does not exist
    /// yet) – the file is moved over, the source is gone afterwards.
    #[test]
    fn install_moves_when_dest_free() {
        let dir = temp_dir("move");
        let src = dir.join("src.exe");
        std::fs::write(&src, b"new-body").unwrap();
        let dest = dir.join("nested").join("dest.exe");

        install(&src, &dest).unwrap();

        assert_eq!(std::fs::read(&dest).unwrap(), b"new-body");
        assert!(!src.exists(), "the source file must be gone after a move");
        std::fs::remove_dir_all(&dir).ok();
    }

    // CreateFileW/CloseHandle: hold a handle on dest WITHOUT
    // FILE_SHARE_DELETE – the scenario plan F4 names as the reason the
    // rename branch fails and the copy fallback must take over.
    #[link(name = "Kernel32")]
    unsafe extern "system" {
        fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            security: *const std::ffi::c_void,
            creation: u32,
            flags: u32,
            template: *const std::ffi::c_void,
        ) -> *const std::ffi::c_void;
        // Signature matched to diagnostics.rs on purpose: two differing
        // extern declarations of the same symbol trip
        // clippy::clashing-extern-declarations.
        fn CloseHandle(h: isize) -> i32;
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// The copy fallback: dest is held by a foreign handle (antivirus /
    /// Explorer-style reader). MEASURED: rename fails with error 5 here
    /// (not 32 – see the probe comment in `replace`), and copy succeeds
    /// because the holder shares WRITE – install must replace the
    /// contents and drop the temp source.
    #[test]
    fn install_falls_back_to_copy_when_dest_busy() {
        let dir = temp_dir("busy");
        let src = dir.join("src.exe");
        std::fs::write(&src, b"fallback-body").unwrap();
        let dest = dir.join("dest.exe");
        std::fs::write(&dest, b"old-body").unwrap();

        // GENERIC_READ with share READ|WRITE (no DELETE), held across
        // the install() call.
        let dest_wide = wide(&dest.to_string_lossy());
        let handle = unsafe {
            CreateFileW(
                dest_wide.as_ptr(),
                0x8000_0000,               // GENERIC_READ
                0x0000_0001 | 0x0000_0002, // FILE_SHARE_READ | FILE_SHARE_WRITE
                std::ptr::null(),
                3, // OPEN_EXISTING
                0,
                std::ptr::null(),
            )
        };
        let invalid_handle = (-1isize) as *const std::ffi::c_void;
        assert_ne!(handle, invalid_handle, "CreateFileW failed to open dest");

        let result = install(&src, &dest);
        unsafe { CloseHandle(handle as isize) };

        result.unwrap_or_else(|e| panic!("install must fall back to copy: {e:#}"));
        assert_eq!(std::fs::read(&dest).unwrap(), b"fallback-body");
        assert!(
            !src.exists(),
            "the temp source must be removed by the fallback"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Both branches failing: the holder shares nothing (share=0), so
    /// rename gives 5 and the copy fallback gives 32 – install must
    /// report the failure and leave both files untouched.
    #[test]
    fn install_reports_error_when_dest_holds_exclusively() {
        let dir = temp_dir("exclusive");
        let src = dir.join("src.exe");
        std::fs::write(&src, b"new-body").unwrap();
        let dest = dir.join("dest.exe");
        std::fs::write(&dest, b"old-body").unwrap();

        let dest_wide = wide(&dest.to_string_lossy());
        let handle = unsafe {
            CreateFileW(
                dest_wide.as_ptr(),
                0x8000_0000, // GENERIC_READ
                0,           // no sharing at all
                std::ptr::null(),
                3, // OPEN_EXISTING
                0,
                std::ptr::null(),
            )
        };
        let invalid_handle = (-1isize) as *const std::ffi::c_void;
        assert_ne!(handle, invalid_handle, "CreateFileW failed to open dest");

        let result = install(&src, &dest);
        unsafe { CloseHandle(handle as isize) };

        assert!(
            result.is_err(),
            "install must fail when neither branch can win"
        );
        assert_eq!(
            std::fs::read(&dest).unwrap(),
            b"old-body",
            "dest must stay untouched"
        );
        assert!(
            src.exists(),
            "the temp source must survive a failed install"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}

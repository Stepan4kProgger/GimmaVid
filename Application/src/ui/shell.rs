use eframe::egui;
use std::{ffi::OsStr, path::Path, sync::Arc, time::Duration};

use crate::state::AppState;

#[repr(C)]
struct WinRect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

/// Work area (screen minus the taskbar) in physical pixels via Win32
/// `SystemParametersInfoW(SPI_GETWORKAREA)`. user32.dll exists on any
/// Windows, so no extra dependency is needed. This is the work area of the
/// primary monitor – the target scenario is a single 1920×1080 screen.
fn windows_work_area_px() -> Option<egui::Rect> {
    unsafe extern "system" {
        fn SystemParametersInfoW(
            ui_action: u32,
            ui_param: u32,
            pv_param: *mut WinRect,
            win_ini: u32,
        ) -> i32;
    }
    const SPI_GETWORKAREA: u32 = 0x0030;
    let mut rect = WinRect {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: standard Win32 call; `pv_param` is a pointer to a local rect.
    let ok = unsafe { SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut rect as *mut WinRect, 0) };
    if ok == 0 || rect.right <= rect.left || rect.bottom <= rect.top {
        return None;
    }
    Some(egui::Rect::from_min_max(
        egui::pos2(rect.left as f32, rect.top as f32),
        egui::pos2(rect.right as f32, rect.bottom as f32),
    ))
}

/// One-time window spawn fit (first frame).
///
/// If the window does not fit into the work area – its bottom edge goes past
/// the screen (typical case: 1920×1080 with display scaling or an old
/// saved position) – we shrink the height and move the window so that it is
/// fully visible. If it fits – nothing is touched (we respect the position
/// and size the user chose themselves).
///
/// Returns `false` if the window data is not ready yet (on the first frame
/// winit may not have provided it): the caller retries on the next frame.
/// `true` – the check was performed (the window was fitted or fits).
pub(super) fn fit_window_to_screen(ctx: &egui::Context) -> bool {
    // Not Windows or the work area could not be obtained – consider the
    // check done, do not fit anything again.
    let Some(work_px) = windows_work_area_px() else {
        return true;
    };
    let viewport = ctx.input(|i| i.viewport().clone());
    // A maximized / fullscreen window covers the work area BY DEFINITION –
    // never "fit" it. On Windows the outer rect of a maximized window
    // includes the invisible DWM resize border that pokes slightly past the
    // screen edges, so the fit check below would fail and the shrink
    // commands would UNMAXIMIZE the window – destroying the restored
    // persisted state (eframe `persistence` saves `maximized: true`; user
    // report 2026-12-30, log «окно не помещается…» right after a
    // maximized-and-closed session). `ViewportInfo::maximized` is the real
    // window state reported by egui-winit every frame (window.is_maximized).
    if viewport.maximized == Some(true) || viewport.fullscreen == Some(true) {
        return true;
    }
    let (Some(outer), Some(inner)) = (viewport.outer_rect, viewport.inner_rect) else {
        return false;
    };
    // The same rescaling factor that egui-winit applies to these rects
    // (egui-zoom × monitor scale_factor) – the coordinates match.
    let ppp = ctx.zoom_factor() * viewport.native_pixels_per_point.unwrap_or(1.0);
    // NaN-safe guard: `!(ppp > 0.0)` on f32 would hide the NaN case.
    if ppp.is_nan() || ppp <= 0.0 {
        return true;
    }
    let work = work_px / ppp;
    const EPS: f32 = 1.0;
    let fits = outer.min.x >= work.min.x - EPS
        && outer.max.x <= work.max.x + EPS
        && outer.min.y >= work.min.y - EPS
        && outer.max.y <= work.max.y + EPS;
    if fits {
        return true;
    }
    tracing::info!("окно не помещается в рабочую область – подгоняем спавн");
    // The window frame (title bar + borders) – measured, not hardcoded.
    let decor = outer.size() - inner.size();
    let margin = 12.0;
    // Minimums match `min_inner_size` in main.rs.
    let new_inner = egui::vec2(
        inner
            .size()
            .x
            .min((work.width() - decor.x - 2.0 * margin).max(960.0)),
        inner
            .size()
            .y
            .min((work.height() - decor.y - margin).max(640.0)),
    );
    // Outer size after the change = inner + frame. Position so that the
    // window fits entirely into the work area: horizontally – centered,
    // vertically – at the top (centered if there is enough room).
    let new_outer = new_inner + decor;
    let x = work.min.x + ((work.width() - new_outer.x) * 0.5).max(0.0);
    let slack = (work.height() - new_outer.y).max(0.0);
    let y = work.min.y + margin.min(slack * 0.5);
    ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(new_inner));
    ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(x, y)));
    true
}

// --- Taskbar attention flash (download errors) -------------------------
//
// Win32 "attention" request: the taskbar button blinks until the user
// activates the window. Used instead of system toast notifications –
// the user asked to be notified about download ERRORS only (decision
// 2026-12-26). user32.dll exists on any Windows, no extra dependency.

type Hwnd = isize;

#[repr(C)]
struct FlashInfoW {
    cb_size: u32,
    hwnd: Hwnd,
    flags: u32,
    timeout: u32,
    count: u32,
}

type EnumWindowsProc = unsafe extern "system" fn(Hwnd, isize) -> i32;

unsafe extern "system" {
    fn FlashWindowEx(info: *const FlashInfoW) -> i32;
    fn EnumWindows(proc: EnumWindowsProc, lparam: isize) -> i32;
    fn GetWindowThreadProcessId(hwnd: Hwnd, pid: *mut u32) -> u32;
    fn IsWindowVisible(hwnd: Hwnd) -> i32;
}

/// The HWND collected by the enumeration callback (synchronous call on
/// the same thread – a plain static is safe here).
static FLASH_HWND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

/// Callback: stop at the first visible top-level window of our process
/// (`lparam` is the PID; the winit window class name is not stable).
unsafe extern "system" fn flash_enum_proc(hwnd: Hwnd, lparam: isize) -> i32 {
    // SAFETY: called by EnumWindows with valid window handles.
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == lparam as u32 && IsWindowVisible(hwnd) != 0 {
            FLASH_HWND.store(hwnd, std::sync::atomic::Ordering::SeqCst);
            return 0; // stop enumeration – the window is found
        }
        1 // keep enumerating
    }
}

/// Blink the taskbar button (caption + thumbnail) until the user
/// activates the window. Called from the download worker thread when a
/// download fails; `FLASHW_TIMERNOUC` stops the animation automatically
/// on focus, so no cancellation is needed.
pub fn flash_taskbar() {
    const FLASHW_ALL: u32 = 3;
    const FLASHW_TIMERNOUC: u32 = 12;
    FLASH_HWND.store(0, std::sync::atomic::Ordering::SeqCst);
    let pid = std::process::id() as isize;
    // SAFETY: standard Win32 calls; `info` points at a local struct.
    unsafe {
        EnumWindows(flash_enum_proc, pid);
        let hwnd = FLASH_HWND.load(std::sync::atomic::Ordering::SeqCst);
        if hwnd == 0 {
            // The window is not created or not visible yet – nothing to flash.
            return;
        }
        let info = FlashInfoW {
            cb_size: std::mem::size_of::<FlashInfoW>() as u32,
            hwnd,
            flags: FLASHW_ALL | FLASHW_TIMERNOUC,
            timeout: 0,
            count: 0,
        };
        if FlashWindowEx(&raw const info) != 0 {
            tracing::info!("панель задач: кнопка мигает (ошибка загрузки)");
        } else {
            tracing::warn!("панель задач: FlashWindowEx вернул 0");
        }
    }
}

/// Open a folder in Explorer.
///
/// The whole sequence runs on a background thread: `ShellExecuteW` can stall
/// for tens of seconds when the shell is sick (observed 2026-12-26: ~30 s
/// before refusing a low-integrity caller with error 5), and the UI thread
/// must never wait on it.
///
/// Attempt order: `ShellExecuteW("open", folder)` first (user decision
/// 2026-12-26 – measured on the user's machine: "open" answers in ~24 ms
/// while "explore" stalls ~30 s and is then refused with error 5 for a
/// low-integrity caller, so "open" first means no visible wait at all),
/// then `ShellExecuteW("explore", folder)` – it forces the Explorer shell
/// itself (useful if the folder's open action is hijacked by another app
/// or "open" is refused on locked-down machines). Both verbs are handled
/// by the ALREADY RUNNING Explorer shell, so no new explorer.exe process is
/// created. This matters because on the test machines a fresh explorer.exe
/// can die during DLL initialization (0xc0000142 – e.g. a broken
/// shell-extension DLL or a shell that is mid-update) while the running
/// shell works fine; this path avoids creating a process altogether.
/// Every attempt is BOUNDED by `SHELL_WAIT`: a stalled call is abandoned
/// (its late result is still logged) and the next attempt proceeds
/// immediately, so the folder opens without a long standstill.
/// Last resort: spawn explorer.exe directly, with verification that the
/// child did not die during DLL init – a blind `spawn()` returns Ok even
/// when the child dies instantly with 0xc0000142, leaving the user with a
/// system error dialog and no folder (see `spawn_explorer_verified`).
pub(super) fn open_folder(state: Arc<AppState>, p: &Path) {
    let owned = p.to_path_buf();
    std::thread::spawn(move || open_folder_background(&state, &owned));
}

/// How long to wait for one `ShellExecuteW` attempt before giving up on it
/// and moving to the next one. A healthy shell answers in milliseconds; a
/// stalled one can block for ~30 s (see the `open_folder` doc).
const SHELL_WAIT: Duration = Duration::from_secs(4);

/// One `ShellExecuteW` attempt with a bounded wait. The call runs on its own
/// thread and logs its own result when it returns – even after the caller
/// gave up waiting (a late result is still useful for diagnosis). Rare
/// corner case: a call that stalls past `SHELL_WAIT` but LATER succeeds
/// could open a second window on top of the next attempt's – accepted trade:
/// on the machines where the timeout actually matters the stalled call ends
/// in a refusal (error 5), i.e. no window, and waiting 30 s in silence is
/// far worse. `None` = no answer within `SHELL_WAIT`.
/// `target` is the object to open – a folder path (from `open_folder`) or
/// a URL (from `open_url`); `label` names the caller in the log lines.
fn shell_execute_bounded(verb: &str, target: &OsStr, label: &str) -> Option<isize> {
    use std::os::windows::ffi::OsStrExt;
    use std::sync::mpsc;

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn ShellExecuteW(
            hwnd: isize,
            verb: *const u16,
            file: *const u16,
            params: *const u16,
            directory: *const u16,
            show_cmd: i32,
        ) -> isize;
    }

    let mut verb_w: Vec<u16> = verb.encode_utf16().collect();
    verb_w.push(0);
    let mut file: Vec<u16> = target.encode_wide().collect();
    file.push(0);
    let (tx, rx) = mpsc::channel();
    let target_log = target.to_string_lossy().into_owned();
    let verb_log = verb.to_string();
    let label_log = label.to_string();
    std::thread::spawn(move || {
        // SAFETY: standard Win32 call; NUL-terminated UTF-16 buffers, no
        // parent window (0), no parameters.
        let h = unsafe {
            ShellExecuteW(
                0,
                verb_w.as_ptr(),
                file.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                1, // SW_SHOWNORMAL
            )
        };
        // Diagnostics: the raw return code (with a plain-language gloss for
        // the common failure values) goes to the application log – visible
        // in the "Log" tab of Advanced settings, so a failing machine can be
        // diagnosed from there without a debugger.
        crate::logging::note(format!(
            "{label_log}: ShellExecuteW(\"{verb_log}\", {target_log}) -> {}{}",
            h,
            shell_error_gloss(h)
        ));
        let _ = tx.send(h);
    });
    rx.recv_timeout(SHELL_WAIT).ok()
}

/// The full attempt chain – runs on a background thread (see `open_folder`).
fn open_folder_background(state: &Arc<AppState>, p: &Path) {
    // 1) "open": handled by the running shell; measured 2026-12-26 to answer
    // in ~24 ms on the machine where "explore" stalls ~30 s and is then
    // refused (error 5) – so it goes FIRST (user decision), no visible wait.
    match shell_execute_bounded("open", p.as_os_str(), "open_folder") {
        // Success: ShellExecuteW returns an instance handle > 32.
        Some(h) if h > 32 => return,
        // Refused – the result was already logged by the worker thread.
        Some(_) => {}
        // Stalled shell – abandoned; its late result still reaches the log.
        None => crate::logging::note(format!(
            "open_folder: ShellExecuteW(\"open\", {}) – нет ответа за {} с, переходим к следующей попытке",
            p.display(),
            SHELL_WAIT.as_secs()
        )),
    }
    // 2) "explore": forces the Explorer shell itself – the fallback for
    // locked-down machines (where "open" may be refused) and for folders
    // whose open action is hijacked by another app.
    match shell_execute_bounded("explore", p.as_os_str(), "open_folder") {
        Some(h) if h > 32 => return,
        Some(_) => {}
        None => crate::logging::note(format!(
            "open_folder: ShellExecuteW(\"explore\", {}) – нет ответа за {} с, переходим к следующей попытке",
            p.display(),
            SHELL_WAIT.as_secs()
        )),
    }
    // 3) Both verbs failed – spawn explorer.exe directly, verified.
    spawn_explorer_verified(state, p);
}

/// Open the original video link in the user's default browser.
///
/// Same pattern as `open_folder` (see its doc): the whole chain runs on a
/// background thread – the UI must never wait on the shell. Attempt order:
/// a bounded-wait `ShellExecuteW("open", url)` (the running shell routes
/// the URL to the default browser), then a fallback `cmd /C start "" <url>`
/// spawned through `process::prepare` (CREATE_NO_WINDOW – invariant §0.1.4:
/// the app is a GUI program, a console child would flash a black window).
/// Every step is logged to the application log; the toast fires ONLY on
/// complete failure.
pub(super) fn open_url(state: Arc<AppState>, url: String) {
    std::thread::spawn(move || open_url_background(&state, &url));
}

fn open_url_background(state: &Arc<AppState>, url: &str) {
    // 1) ShellExecuteW("open", url) – no new process, handled by the shell.
    match shell_execute_bounded("open", OsStr::new(url), "open_url") {
        // Success: ShellExecuteW returns an instance handle > 32.
        Some(h) if h > 32 => return,
        Some(_) => {}
        None => crate::logging::note(format!(
            "open_url: ShellExecuteW(\"open\", {url}) – нет ответа за {} с, переходим к следующей попытке",
            SHELL_WAIT.as_secs()
        )),
    }
    // 2) Fallback: `cmd /C start "" <url>`. The URL is quoted for cmd (it
    // splits arguments on spaces and `&`); a double quote is invalid in a
    // URL and is stripped so it cannot break out of the quoting.
    crate::logging::note(format!(
        "open_url: ShellExecuteW не сработал для {url}, пробую cmd /C start"
    ));
    let mut cmd = std::process::Command::new("cmd");
    use std::os::windows::process::CommandExt as _;
    cmd.arg("/C")
        .raw_arg(format!("start \"\" \"{}\"", url.replace('"', "")));
    crate::process::prepare(&mut cmd);
    match cmd.spawn() {
        Ok(mut child) => match child.wait() {
            Ok(st) if st.success() => {
                crate::logging::note(format!("open_url: start открыл ссылку {url}"));
                return;
            }
            Ok(st) => crate::logging::note(format!(
                "open_url: cmd /C start завершился с кодом {:?}",
                st.code()
            )),
            Err(e) => crate::logging::note(format!("open_url: ошибка ожидания cmd: {e}")),
        },
        Err(e) => crate::logging::note(format!("open_url: ошибка запуска cmd: {e}")),
    }
    // Complete failure – tell the user cleanly instead of pretending success.
    crate::logging::note("open_url: все попытки открыть ссылку провалились");
    state.notify("Не удалось открыть ссылку в браузере.", false);
}

/// Plain-language gloss for the common ShellExecuteW failure codes (the
/// result is <= 32 on failure). Empty string for anything else – the raw
/// number in the log is still enough for diagnosis.
fn shell_error_gloss(h: isize) -> &'static str {
    match h {
        2 => " (файл не найден)",
        3 => " (путь не найден)",
        5 => " (доступ запрещён)",
        8 => " (недостаточно памяти / приложение не запустилось)",
        26 => " (нарушение разделения доступа к файлу)",
        31 => " (нет приложения, связанного с этим файлом)",
        _ => "",
    }
}

/// Spawn explorer.exe for `p` and verify the child did not die during DLL
/// initialization (the 0xc0000142 case). Retries once, then reports a clean
/// error through the toast queue. Runs on a background thread – never call
/// this from the UI thread, it blocks for up to ~2 seconds.
fn spawn_explorer_verified(state: &Arc<AppState>, p: &Path) {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    crate::logging::note(format!(
        "open_folder: ShellExecuteW не сработал, запускаю explorer.exe для {}",
        p.display()
    ));
    const ATTEMPTS: u32 = 2;
    for attempt in 0..ATTEMPTS {
        let mut child = match Command::new("explorer")
            .raw_arg(format!("\"{}\"", p.display()))
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                crate::logging::note(format!("open_folder: ошибка запуска explorer: {e}"));
                if attempt + 1 < ATTEMPTS {
                    std::thread::sleep(Duration::from_millis(400));
                }
                continue;
            }
        };
        crate::logging::note(format!(
            "open_folder: explorer.exe запущен, pid={}",
            child.id()
        ));
        // Give the child a moment to either raise its window or die during
        // DLL init. 900 ms is enough to catch the 0xc0000142 failure while
        // staying responsive.
        std::thread::sleep(Duration::from_millis(900));
        match child.try_wait() {
            // Still running – the Explorer window is up. Success. Hand the
            // child to a waiter thread so its eventual exit code is logged
            // too: a delayed 0xc0000142 death would otherwise be invisible
            // in the log even though the user still sees the system dialog.
            Ok(None) => {
                let pid = child.id();
                std::thread::spawn(move || {
                    let line = match child.wait() {
                        Ok(st) => match st.code() {
                            Some(c) if c < 0 => format!(
                                "explorer (pid={pid}) завершился с кодом {c:#X} ({c}) – сбой инициализации DLL"
                            ),
                            Some(c) => format!("explorer (pid={pid}) завершился с кодом {c}"),
                            None => {
                                format!("explorer (pid={pid}) завершён без кода возврата")
                            }
                        },
                        Err(e) => format!("explorer (pid={pid}): ошибка ожидания – {e}"),
                    };
                    crate::logging::note(format!("open_folder: {line}"));
                });
                return;
            }
            Ok(Some(status)) => {
                // Exited early. A small exit code (0, 1, …) means explorer
                // delegated to the running shell or opened quickly –
                // success. An NTSTATUS failure code (high bit set, e.g.
                // 0xC0000142 – negative as i32) means DLL init failed –
                // fall through and retry.
                let failed = status.code().is_some_and(|c| c < 0);
                match status.code() {
                    Some(c) if c < 0 => crate::logging::note(format!(
                        "open_folder: explorer завершился с кодом {c:#X} ({c}) – сбой инициализации DLL"
                    )),
                    Some(c) => {
                        crate::logging::note(format!("open_folder: explorer вышел с кодом {c}"));
                    }
                    None => {
                        crate::logging::note("open_folder: explorer завершён без кода возврата");
                    }
                }
                if !failed {
                    return;
                }
            }
            // try_wait itself errored – treat this attempt as failed.
            Err(e) => {
                crate::logging::note(format!("open_folder: ошибка try_wait: {e}"));
            }
        }
        // This attempt failed; retry once after a short pause (0xc0000142 is
        // often transient while the shell or an update is churning).
        if attempt + 1 < ATTEMPTS {
            std::thread::sleep(Duration::from_millis(400));
        }
    }

    crate::logging::note("open_folder: все попытки открыть папку провалились");
    // All attempts failed – tell the user cleanly instead of pretending success.
    state.notify(
        "Не удалось открыть папку. Попробуйте открыть её в проводнике вручную.",
        false,
    );
}

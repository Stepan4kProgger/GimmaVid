#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;
mod cookies;
mod download;
mod filename;
mod format;
mod history;
mod info;
mod logging;
mod process;
mod server;
mod state;
mod ui;
mod util;

use std::sync::Arc;
use tracing_subscriber::{layer::Layer, layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

use crate::{config::Config, history::History, state::AppState};

fn main() -> anyhow::Result<()> {
    // Console fmt output + an in-memory ring buffer for the "Log" tab in
    // Advanced settings. Both layers share one filter: otherwise the log
    // buffer would see everything, including TRACE spam from the graphics
    // backend on every mouse movement.
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info"))
        .add_directive("wgpu=off".parse().expect("валидный tracing-директив"))
        .add_directive("naga=off".parse().expect("валидный tracing-директив"));
    tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer().with_filter(filter.clone()))
        .with(logging::MemoryLayer.with_filter(filter))
        .init();

    log_process_context();

    // Move config/history from the working folder to %APPDATA% (one-time).
    config::migrate_legacy_files();

    let cfg = Config::load();
    let history = if cfg.clear_history_on_startup {
        let mut h = History::load();
        h.clear();
        let _ = h.save();
        h
    } else {
        History::load()
    };
    let state = Arc::new(AppState::new(cfg, history));

    // Local HTTP server for the browser extension (port as in the Java version).
    {
        let c = state.config.read();
        if c.server_enabled {
            let stop = server::start(Arc::clone(&state), c.server_port);
            *state.extension_server_stop.lock() = stop;
        }
    }

    let mut wgpu_config = eframe::egui_wgpu::WgpuConfiguration::default();

    if let eframe::egui_wgpu::WgpuSetup::CreateNew(setup) = &mut wgpu_config.wgpu_setup {
        setup.instance_descriptor.backends = eframe::wgpu::Backends::DX12;
    }

    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size([1200.0, 820.0])
            .with_min_inner_size([960.0, 640.0])
            .with_title("GimmaVid")
            .with_icon(app_icon()),
        wgpu_options: wgpu_config,
        ..Default::default()
    };

    eframe::run_native(
        "GimmaVid",
        options,
        Box::new(move |cc| Ok(Box::new(ui::App::new(cc, state)))),
    )
    .map_err(|e| anyhow::anyhow!("eframe: {e}"))
}

/// Window/taskbar icon: 256x256 PNG embedded from resources/icon.png
/// (lossless downscale of the master GimmaVidIcon.png). eframe applies it
/// at runtime on Windows (big + small icon); an invalid/missing asset falls
/// back to the default egui icon instead of crashing the startup.
fn app_icon() -> eframe::egui::IconData {
    eframe::icon_data::from_png_bytes(include_bytes!("../resources/icon.png"))
        .unwrap_or_default()
}

/// Diagnostics for the "open folder" investigation: log the process context
/// at startup. A restricted context (e.g. low integrity level) explains
/// ShellExecuteW error 5 and child-process failures such as 0xc0000142;
/// these lines show which context the app actually runs in.
fn log_process_context() {
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn OpenProcessToken(proc: isize, access: u32, token: *mut isize) -> i32;
        fn GetTokenInformation(token: isize, class: u32, info: *mut u8, len: u32, ret: *mut u32) -> i32;
        fn CloseHandle(h: isize) -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> isize;
        fn GetCurrentProcessId() -> u32;
        fn ProcessIdToSessionId(pid: u32, session: *mut u32) -> i32;
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> isize;
        fn QueryFullProcessImageNameW(proc: isize, flags: u32, name: *mut u16, size: *mut u32) -> i32;
        fn GetCommandLineW() -> *const u16;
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
                // The buffer holds SID_AND_ATTRIBUTES: label.pSid points at
                // the SID. SID layout: byte 0 = revision, byte 1 =
                // sub-authority count, bytes 2..8 = identifier authority,
                // then the RIDs (4 bytes each); the last one is integrity.
                let sid_bytes = sid_ptr as *const u8;
                let count = *sid_bytes.add(1) as usize;
                let len = 8 + count * 4;
                let sid = std::slice::from_raw_parts(sid_ptr as *const u8, len);
                let rid = u32::from_ne_bytes(sid[len - 4..].try_into().unwrap());
                integrity = match rid {
                    4096 => "4096 (низкий)".to_string(),
                    8192 => "8192 (средний)".to_string(),
                    _ => rid.to_string(),
                };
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
    // something launched it from a restricted context — the parent's PID and
    // image path identify that launcher.
    let mut parent = String::from("?");
    unsafe {
        let mut pbi = [0u8; 48];
        let mut pret = 0u32;
        let h = OpenProcess(0x1000, 0, GetCurrentProcessId()); // PROCESS_QUERY_LIMITED_INFORMATION
        if h != 0
            && NtQueryInformationProcess(h, 0, pbi.as_mut_ptr(), 48, &mut pret) == 0
        {
            // PROCESS_BASIC_INFORMATION (x64): Reserved1(0,4)+pad,
            // PebBaseAddress(8), AffinityMask(16), BasePriority(24,4)+pad,
            // UniqueProcessId(32), InheritedFromUniqueProcessId(40).
            let parent_pid =
                u64::from_ne_bytes(pbi[40..48].try_into().unwrap()) as u32;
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
                parent = format!("pid={parent_pid} (процесс уже закрыт)");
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

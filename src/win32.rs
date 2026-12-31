use std::num::NonZeroIsize;
use std::path::Path;

use raw_window_handle::{
    DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, RawDisplayHandle,
    RawWindowHandle, Win32WindowHandle, WindowHandle, WindowsDisplayHandle,
};

#[derive(Clone, Copy)]
pub struct HwndHandle(pub usize);

impl HasWindowHandle for HwndHandle {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        let Some(hwnd) = NonZeroIsize::new(self.0 as isize) else {
            return Err(HandleError::Unavailable);
        };
        let handle = Win32WindowHandle::new(hwnd);
        Ok(unsafe { WindowHandle::borrow_raw(RawWindowHandle::Win32(handle)) })
    }
}

impl HasDisplayHandle for HwndHandle {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        Ok(unsafe {
            DisplayHandle::borrow_raw(RawDisplayHandle::Windows(WindowsDisplayHandle::new()))
        })
    }
}

pub fn extract_hwnd(window: &gpui::Window) -> Option<HwndHandle> {
    let handle = HasWindowHandle::window_handle(window).ok()?;
    match handle.as_raw() {
        RawWindowHandle::Win32(win32) => Some(HwndHandle(win32.hwnd.get() as usize)),
        _ => None,
    }
}

/// Applies the embedded resource icon (ID 1 in `resources/app.rc`) to the Win32 window.
pub fn set_window_icon_from_resource(hwnd: HwndHandle) {
    #[cfg(target_os = "windows")]
    {
        use std::ffi::c_void;

        const IMAGE_ICON: u32 = 1;
        const LR_DEFAULTSIZE: u32 = 0x0040;
        const LR_SHARED: u32 = 0x8000;
        const WM_SETICON: u32 = 0x0080;
        const ICON_SMALL: usize = 0;
        const ICON_BIG: usize = 1;

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetModuleHandleW(lp_module_name: *const u16) -> *mut c_void;
        }
        #[link(name = "user32")]
        unsafe extern "system" {
            fn LoadImageW(
                h_inst: *mut c_void,
                name: *const u16,
                img_type: u32,
                cx: i32,
                cy: i32,
                fu_load: u32,
            ) -> *mut c_void;
            fn SendMessageW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> isize;
        }

        unsafe {
            let hinst = GetModuleHandleW(std::ptr::null());
            let icon_res = std::ptr::without_provenance::<u16>(1);
            let icon_small = LoadImageW(hinst, icon_res, IMAGE_ICON, 16, 16, LR_SHARED);
            let icon_big = LoadImageW(
                hinst,
                icon_res,
                IMAGE_ICON,
                32,
                32,
                LR_DEFAULTSIZE | LR_SHARED,
            );
            if !icon_small.is_null() {
                SendMessageW(hwnd.0 as isize, WM_SETICON, ICON_SMALL, icon_small as isize);
            }
            if !icon_big.is_null() {
                SendMessageW(hwnd.0 as isize, WM_SETICON, ICON_BIG, icon_big as isize);
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    let _ = hwnd;
}

/// Returns the current Windows user locale name (e.g. `"ja-JP"`, `"en-US"`).
pub fn system_locale_name() -> String {
    #[cfg(target_os = "windows")]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetUserDefaultLocaleName(lp_locale_name: *mut u16, cch_locale_name: i32) -> i32;
        }
        let mut buf = [0u16; 85];
        let len = unsafe { GetUserDefaultLocaleName(buf.as_mut_ptr(), buf.len() as i32) };
        if len > 1 {
            return String::from_utf16_lossy(&buf[..(len as usize - 1)]);
        }
    }
    std::env::var("LANG").unwrap_or_else(|_| "en-US".to_string())
}

/// Opens a file with its Windows default associated application via `ShellExecuteW`.
/// Initializes COM (STA) for the duration of the call when invoked on a background worker thread.
pub fn open_with_default_app(path: &Path) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        use std::ffi::c_void;
        use std::os::windows::ffi::OsStrExt;
        const SW_SHOWNORMAL: i32 = 1;
        const COINIT_APARTMENTTHREADED: u32 = 0x2;
        const COINIT_DISABLE_OLE1DDE: u32 = 0x4;

        #[link(name = "ole32")]
        unsafe extern "system" {
            fn CoInitializeEx(pv_reserved: *mut c_void, dw_co_init: u32) -> i32;
            fn CoUninitialize();
        }
        #[link(name = "shell32")]
        unsafe extern "system" {
            fn ShellExecuteW(
                hwnd: isize,
                lp_operation: *const u16,
                lp_file: *const u16,
                lp_parameters: *const u16,
                lp_directory: *const u16,
                n_show_cmd: i32,
            ) -> isize;
        }

        let op: Vec<u16> = "open".encode_utf16().chain(std::iter::once(0)).collect();
        let file: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let dir: Option<Vec<u16>> = path.parent().map(|p| {
            p.as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect()
        });
        let ret = unsafe {
            let hr = CoInitializeEx(
                std::ptr::null_mut(),
                COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE,
            );
            let res = ShellExecuteW(
                0,
                op.as_ptr(),
                file.as_ptr(),
                std::ptr::null(),
                dir.as_ref().map_or(std::ptr::null(), |d| d.as_ptr()),
                SW_SHOWNORMAL,
            );
            if hr >= 0 {
                CoUninitialize();
            }
            res
        };
        if ret > 32 {
            Ok(())
        } else {
            Err(format!("ShellExecuteW failed (code {ret})"))
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = path;
        Err("Not supported on non-Windows platforms".to_string())
    }
}

/// Reveals a file in Windows Explorer (`explorer.exe /select,"<path>"`).
pub fn reveal_in_explorer(path: &Path) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let clean = path.to_string_lossy();
        let arg = format!("/select,\"{}\"", clean.strip_prefix(r"\\?\").unwrap_or(&clean));
        std::process::Command::new("explorer.exe")
            .raw_arg(arg)
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("explorer.exe failed: {e}"))
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = path;
        Err("Not supported on non-Windows platforms".to_string())
    }
}

/// Opens the parent directory of `path` in Windows Terminal (`wt.exe -d <dir>`),
/// falling back to `cmd.exe` if Windows Terminal is not installed.
pub fn open_folder_in_terminal(path: &Path) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let dir = if path.is_dir() {
            path
        } else {
            path.parent().unwrap_or(path)
        };
        let raw = dir.to_string_lossy();
        let clean = raw.strip_prefix(r"\\?\").unwrap_or(&raw);

        if std::process::Command::new("wt.exe")
            .arg("-d")
            .arg(clean)
            .spawn()
            .is_ok()
        {
            return Ok(());
        }

        std::process::Command::new("cmd.exe")
            .args(["/C", "start", "", "cmd.exe", "/K"])
            .raw_arg(format!("cd /d \"{clean}\""))
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("terminal launch failed: {e}"))
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = path;
        Err("Not supported on non-Windows platforms".to_string())
    }
}

/// Opens `path` at an optional 1-based line number in VS Code (`code -g <path>:<line>`).
/// Returns a clean error message (never panics or crashes) if VS Code is not installed.
pub fn open_in_external_editor(path: &Path, line: Option<usize>) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let raw = path.to_string_lossy();
        let clean = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
        let target = match line {
            Some(l) if l > 0 => format!("{clean}:{l}"),
            _ => clean.to_string(),
        };

        for bin in ["code.cmd", "code"] {
            if std::process::Command::new(bin)
                .args(["-g", &target])
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .is_ok()
            {
                return Ok(());
            }
        }
        Err("VS Code ('code') is not found in PATH".to_string())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (path, line);
        Err("Not supported on non-Windows platforms".to_string())
    }
}

/// Best-effort attaches to the parent process's console when running a `windows_subsystem = "windows"`
/// binary from a terminal (e.g., `--uninstall --yes`). No-op if no parent console exists.
pub fn attach_parent_console() {
    #[cfg(target_os = "windows")]
    {
        const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn AttachConsole(dw_process_id: u32) -> i32;
        }
        unsafe {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

/// Shows a synchronous Win32 Yes/No confirmation `MessageBoxW`.
/// ONLY call outside the GPUI UI thread (e.g. CLI `--uninstall` before GPUI starts, or a dedicated worker thread).
pub fn message_box_confirm_blocking(title: &str, message: &str) -> bool {
    #[cfg(target_os = "windows")]
    {
        const MB_YESNO: u32 = 0x0000_0004;
        const MB_ICONWARNING: u32 = 0x0000_0030;
        const MB_DEFBUTTON2: u32 = 0x0000_0100;
        const IDYES: i32 = 6;
        run_message_box_raw(title, message, MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2) == IDYES
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (title, message);
        false
    }
}

/// Shows a synchronous Win32 informational/warning `MessageBoxW`.
/// ONLY call outside the GPUI UI thread (e.g. CLI `--uninstall` before GPUI starts, or a dedicated worker thread).
pub fn message_box_info_blocking(title: &str, message: &str, is_warning: bool) {
    #[cfg(target_os = "windows")]
    {
        const MB_OK: u32 = 0x0000_0000;
        const MB_ICONWARNING: u32 = 0x0000_0030;
        const MB_ICONINFORMATION: u32 = 0x0000_0040;
        let icon = if is_warning {
            MB_ICONWARNING
        } else {
            MB_ICONINFORMATION
        };
        let _ = run_message_box_raw(title, message, MB_OK | icon);
    }
    #[cfg(not(target_os = "windows"))]
    let _ = (title, message, is_warning);
}

#[cfg(target_os = "windows")]
fn run_message_box_raw(title: &str, message: &str, flags: u32) -> i32 {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn MessageBoxW(
            hwnd: isize,
            lp_text: *const u16,
            lp_caption: *const u16,
            u_type: u32,
        ) -> i32;
    }
    let text_w: Vec<u16> = message.encode_utf16().chain(std::iter::once(0)).collect();
    let title_w: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe { MessageBoxW(0, text_w.as_ptr(), title_w.as_ptr(), flags) }
}

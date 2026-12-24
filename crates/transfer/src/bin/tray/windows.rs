use std::{
    cell::RefCell,
    ffi::{OsStr, OsString},
    io,
    mem::size_of,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        io::{FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    process::{Command, ExitCode},
    ptr::null_mut,
};

use anyhow::{Context, Result, bail};
use clap::Parser;
use pulsar_transfer::{
    enrollment::Enrollment,
    status::{self, Phase, Snapshot},
};
use windows_sys::{
    Win32::{
        Foundation::{
            ERROR_ALREADY_EXISTS, GetLastError, GlobalFree, HWND, LPARAM, LRESULT, POINT, WPARAM,
        },
        System::{
            DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData},
            LibraryLoader::GetModuleHandleW,
            Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock},
            SystemInformation::GetSystemDirectoryW,
            Threading::CreateMutexW,
        },
        UI::{
            Shell::{
                NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
                NIM_SETFOCUS, NIM_SETVERSION, NIN_SELECT, NINF_KEY, NOTIFYICON_VERSION_4,
                NOTIFYICONDATAW, Shell_NotifyIconW, ShellExecuteW,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{PCWSTR, w},
};

const CLASS: PCWSTR = w!("PulsarReceiverTray");
const TITLE: PCWSTR = w!("Pulsar Receiver");
const TRAY_MESSAGE: u32 = WM_APP + 1;
const NIN_KEYSELECT: u32 = NIN_SELECT | NINF_KEY;
const REFRESH_TIMER: usize = 1;
const OPEN_FOLDER: u32 = 1;
const SHOW_RECENT: u32 = 2;
const OPEN_LOG: u32 = 3;
const EXIT_TRAY: u32 = 4;
const SHOW_CODE: u32 = 5;
const COPY_CODE: u32 = 6;
const CF_UNICODETEXT: u32 = 13;

#[derive(Parser)]
#[command(version, about = "Pulsar background receiver status")]
struct Options {
    /// Directory containing the receiver's status and pairing.
    #[arg(long, default_value_os_t = status::default_directory())]
    state_dir: PathBuf,
}

pub fn run() -> ExitCode {
    let options = match Options::try_parse() {
        Ok(options) => options,
        Err(error) => {
            alert(null_mut(), &error.to_string());
            return if error.use_stderr() {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            };
        }
    };
    if let Err(error) = run_window(options.state_dir) {
        alert(
            null_mut(),
            &format!("Could not start the Pulsar tray.\r\n\r\n{error:#}"),
        );
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn run_window(state_dir: PathBuf) -> Result<()> {
    // All calls run on the desktop thread. The hidden, top-level window also
    // receives the broadcast from Explorer when the taskbar is recreated.
    unsafe {
        let mutex = CreateMutexW(std::ptr::null(), 0, w!("Local\\PulsarReceiverTray"));
        if mutex.is_null() {
            return Err(io::Error::last_os_error()).context("open tray instance mutex");
        }
        let already_running = GetLastError() == ERROR_ALREADY_EXISTS;
        let _instance_lock = OwnedHandle::from_raw_handle(mutex);
        if already_running {
            return Ok(());
        }
        let instance = GetModuleHandleW(std::ptr::null());
        let taskbar_created = RegisterWindowMessageW(w!("TaskbarCreated"));
        if instance.is_null() || taskbar_created == 0 {
            return Err(io::Error::last_os_error()).context("initialize tray window");
        }
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            lpszClassName: CLASS,
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 {
            return Err(io::Error::last_os_error()).context("register tray window");
        }
        let tray = Tray {
            state_dir: std::path::absolute(state_dir)?,
            taskbar_created,
            shown: RefCell::new(None),
        };
        let window = CreateWindowExW(
            0,
            CLASS,
            TITLE,
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            instance,
            std::ptr::null(),
        );
        if window.is_null() {
            return Err(io::Error::last_os_error()).context("create tray window");
        }
        // The Tray remains alive until the window is destroyed and the loop exits.
        SetWindowLongPtrW(window, GWLP_USERDATA, (&raw const tray) as isize);
        if SetTimer(window, REFRESH_TIMER, 1_000, None) == 0 {
            let error = io::Error::last_os_error();
            DestroyWindow(window);
            return Err(error).context("start tray refresh timer");
        }
        tray.refresh(window);
        let mut message = MSG::default();
        loop {
            match GetMessageW(&mut message, null_mut(), 0, 0) {
                -1 => {
                    let error = io::Error::last_os_error();
                    DestroyWindow(window);
                    return Err(error).context("read tray window message");
                }
                0 => return Ok(()),
                _ => {
                    TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
        }
    }
}

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // Use a shared reference because a menu or dialog can dispatch window messages.
    let tray = unsafe { (GetWindowLongPtrW(window, GWLP_USERDATA) as *const Tray).as_ref() };
    if let Some(tray) = tray {
        match message {
            WM_TIMER if wparam == REFRESH_TIMER => tray.refresh(window),
            TRAY_MESSAGE => match (lparam as u32) & 0xffff {
                WM_CONTEXTMENU => tray.menu(window),
                NIN_SELECT | NIN_KEYSELECT => tray.show_recent(window),
                _ => {}
            },
            WM_DESTROY => unsafe {
                KillTimer(window, REFRESH_TIMER);
                Shell_NotifyIconW(NIM_DELETE, &icon_data(window));
                PostQuitMessage(0);
            },
            _ if message == tray.taskbar_created => {
                tray.shown.borrow_mut().take();
                tray.refresh(window);
            }
            _ => return unsafe { DefWindowProcW(window, message, wparam, lparam) },
        }
        0
    } else {
        unsafe { DefWindowProcW(window, message, wparam, lparam) }
    }
}

struct Tray {
    state_dir: PathBuf,
    taskbar_created: u32,
    shown: RefCell<Option<Presentation>>,
}

impl Tray {
    fn snapshot(&self) -> Option<Snapshot> {
        Snapshot::read(&self.state_dir).ok()
    }

    fn enrollment(&self) -> Option<Enrollment> {
        Enrollment::read(&self.state_dir)
            .ok()
            .flatten()
            .filter(|saved| saved.registered)
    }

    fn refresh(&self, window: HWND) {
        let presentation = Presentation::from_snapshot(self.snapshot().as_ref());
        let registered = {
            let shown = self.shown.borrow();
            if shown.as_ref() == Some(&presentation) {
                return;
            }
            shown.is_some()
        };
        let mut data = icon_data(window);
        data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP;
        data.uCallbackMessage = TRAY_MESSAGE;
        let tooltip = format!("Pulsar: {}", presentation.summary);
        let mut offset = 0;
        for character in tooltip.chars() {
            if offset + character.len_utf16() >= data.szTip.len() {
                break;
            }
            offset += character.encode_utf16(&mut data.szTip[offset..]).len();
        }
        let visible = unsafe {
            data.hIcon = LoadIconW(null_mut(), presentation.icon);
            if registered && Shell_NotifyIconW(NIM_MODIFY, &data) != 0 {
                true
            } else if Shell_NotifyIconW(NIM_ADD, &data) != 0 {
                data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
                Shell_NotifyIconW(NIM_SETVERSION, &data);
                true
            } else {
                false
            }
        };
        self.shown.replace(visible.then_some(presentation));
    }

    fn menu(&self, window: HWND) {
        let snapshot = self.snapshot();
        let presentation = Presentation::from_snapshot(snapshot.as_ref());
        let summary = wide(&presentation.summary.replace('&', "&&"));
        let code_flags = if self.enrollment().is_some() {
            MF_STRING
        } else {
            MF_STRING | MF_GRAYED
        };
        let mut cursor = POINT::default();
        let selected = unsafe {
            if GetCursorPos(&mut cursor) == 0 {
                return;
            }
            let menu = CreatePopupMenu();
            if menu.is_null() {
                return;
            }
            AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, summary.as_ptr());
            AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
            AppendMenuW(
                menu,
                code_flags,
                SHOW_CODE as usize,
                w!("Show pairing code"),
            );
            AppendMenuW(
                menu,
                code_flags,
                COPY_CODE as usize,
                w!("Copy pairing code"),
            );
            AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
            let folder_flags = if snapshot.is_some() {
                MF_STRING
            } else {
                MF_STRING | MF_GRAYED
            };
            AppendMenuW(
                menu,
                folder_flags,
                OPEN_FOLDER as usize,
                w!("Open receiving folder"),
            );
            AppendMenuW(
                menu,
                MF_STRING,
                SHOW_RECENT as usize,
                w!("Status and recent receipts"),
            );
            AppendMenuW(menu, MF_STRING, OPEN_LOG as usize, w!("Open receive log"));
            AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
            AppendMenuW(menu, MF_STRING, EXIT_TRAY as usize, w!("Exit tray"));
            SetForegroundWindow(window);
            let selected = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_RIGHTBUTTON,
                cursor.x,
                cursor.y,
                0,
                window,
                std::ptr::null(),
            );
            PostMessageW(window, WM_NULL, 0, 0);
            DestroyMenu(menu);
            Shell_NotifyIconW(NIM_SETFOCUS, &icon_data(window));
            selected as u32
        };
        match selected {
            OPEN_FOLDER => {
                if let Some(snapshot) = snapshot {
                    let path = wide(snapshot.receive_dir);
                    let result = unsafe {
                        ShellExecuteW(
                            window,
                            w!("open"),
                            path.as_ptr(),
                            std::ptr::null(),
                            std::ptr::null(),
                            SW_SHOWNORMAL,
                        )
                    };
                    if result as isize <= 32 {
                        alert(window, "Could not open the receiving folder.");
                    }
                }
            }
            SHOW_RECENT => self.show_recent(window),
            SHOW_CODE | COPY_CODE => self.show_code(window, selected == COPY_CODE),
            OPEN_LOG => {
                if let Err(error) = open_log(&self.state_dir.join(status::LOG_FILE)) {
                    alert(
                        window,
                        &format!("Could not open the receive log.\r\n\r\n{error:#}"),
                    );
                }
            }
            EXIT_TRAY => unsafe {
                DestroyWindow(window);
            },
            _ => {}
        }
    }

    fn show_code(&self, window: HWND, copy: bool) {
        let Some(saved) = self.enrollment() else {
            alert(window, "No registered pairing code is available yet.");
            return;
        };
        let code = saved.pairing.share_code();
        if copy {
            if copy_to_clipboard(window, &code).is_err() {
                alert(window, "Could not copy the pairing code. Try again.");
            }
        } else {
            let message = wide(format!(
                "Pairing code\r\n{code}\r\n\r\nPair ID for relay administration\r\n{}",
                saved.pairing.pair_id()
            ));
            unsafe {
                MessageBoxW(window, message.as_ptr(), TITLE, MB_OK | MB_ICONINFORMATION);
            }
        }
    }

    fn show_recent(&self, window: HWND) {
        let snapshot = self.snapshot();
        let mut text = Presentation::from_snapshot(snapshot.as_ref()).summary;
        if let Some(snapshot) = snapshot {
            if let Some(detail) = snapshot.detail {
                text.push_str(&format!("\r\n{detail}"));
            }
            text.push_str("\r\n\r\nRecent receipts");
            if snapshot.recent.is_empty() {
                text.push_str("\r\nNo receipts yet.");
            }
            for receipt in snapshot.recent {
                let name = receipt
                    .name
                    .as_deref()
                    .unwrap_or("Text message (see receive log)");
                text.push_str(&format!("\r\n{name}  ·  {} bytes", receipt.bytes));
            }
        }
        let message = wide(text);
        unsafe {
            MessageBoxW(window, message.as_ptr(), TITLE, MB_OK | MB_ICONINFORMATION);
        }
    }
}

fn copy_to_clipboard(window: HWND, value: &str) -> io::Result<()> {
    let text = wide(value);
    unsafe {
        let memory = GlobalAlloc(GMEM_MOVEABLE, text.len() * size_of::<u16>());
        if memory.is_null() {
            return Err(io::Error::last_os_error());
        }
        let buffer = GlobalLock(memory).cast::<u16>();
        if buffer.is_null() {
            let error = io::Error::last_os_error();
            GlobalFree(memory);
            return Err(error);
        }
        std::ptr::copy_nonoverlapping(text.as_ptr(), buffer, text.len());
        GlobalUnlock(memory);

        let result = if OpenClipboard(window) == 0 {
            Err(io::Error::last_os_error())
        } else {
            let result =
                if EmptyClipboard() == 0 || SetClipboardData(CF_UNICODETEXT, memory).is_null() {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                };
            CloseClipboard();
            result
        };
        if result.is_err() {
            GlobalFree(memory);
        }
        result
    }
}

#[derive(PartialEq, Eq)]
struct Presentation {
    summary: String,
    icon: PCWSTR,
}

impl Presentation {
    fn from_snapshot(snapshot: Option<&Snapshot>) -> Self {
        let (summary, icon) = match snapshot {
            None => ("Receiver status unavailable".into(), IDI_WARNING),
            Some(snapshot) if snapshot.phase == Phase::Stopped => {
                ("Receiver stopped".into(), IDI_APPLICATION)
            }
            Some(snapshot) if snapshot.phase == Phase::Fault => (
                if snapshot.is_stale() {
                    "Receiver fault (last reported)"
                } else {
                    "Receiver fault"
                }
                .into(),
                IDI_ERROR,
            ),
            Some(snapshot) if snapshot.is_stale() => {
                ("Receiver offline (stale heartbeat)".into(), IDI_WARNING)
            }
            Some(snapshot) => match snapshot.phase {
                Phase::Connecting => ("Connecting to relay".into(), IDI_WARNING),
                Phase::Reconnecting => ("Reconnecting to relay".into(), IDI_WARNING),
                Phase::Waiting => (
                    if snapshot.peer_online {
                        "Peer online · ready to receive"
                    } else {
                        "Online · waiting for a sender"
                    }
                    .into(),
                    IDI_INFORMATION,
                ),
                Phase::Receiving => {
                    let summary = match snapshot.file.as_ref() {
                        Some(file) => format!(
                            "Receiving {} / {} bytes · {}",
                            file.bytes, file.size, file.name
                        ),
                        None => "Receiving file".into(),
                    };
                    (summary, IDI_INFORMATION)
                }
                Phase::Stopped | Phase::Fault => unreachable!("terminal phases handled above"),
            },
        };
        Self { summary, icon }
    }
}

fn icon_data(window: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: window,
        uID: 1,
        ..Default::default()
    }
}

fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
    text.as_ref().encode_wide().chain([0]).collect()
}

fn alert(window: HWND, text: &str) {
    let text = wide(text);
    unsafe {
        MessageBoxW(window, text.as_ptr(), TITLE, MB_OK);
    }
}

fn open_log(log: &Path) -> Result<()> {
    if !log.try_exists()? {
        bail!("The receiver has not created {} yet.", log.display());
    }
    let mut system = [0; 260];
    let len = unsafe { GetSystemDirectoryW(system.as_mut_ptr(), system.len() as u32) } as usize;
    if len == 0 || len >= system.len() {
        bail!("Could not find the Windows system directory.");
    }
    let notepad = PathBuf::from(OsString::from_wide(&system[..len])).join("notepad.exe");
    Command::new(notepad).arg(log).spawn()?;
    Ok(())
}

//! The system-wide quick search hotkey and the notification area (tray) icon.
//!
//! Both belong to a hidden window on their own thread, because they have to work while the main
//! window is hidden and `eframe` only runs the app's logic now and then. The hotkey shows the bar
//! straight from this thread, so it appears without waiting for a repaint of the hidden main window;
//! the bar then takes the foreground, which Windows allows the process that received a hotkey.

// The hotkey and tray icon exist on Windows only; elsewhere this is the parser and a stub.
#![cfg_attr(not(windows), allow(dead_code))]

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};

const MOD_ALT: u32 = 0x1;
const MOD_CONTROL: u32 = 0x2;
const MOD_SHIFT: u32 = 0x4;
const MOD_WIN: u32 = 0x8;

/// A key combination, in the terms `RegisterHotKey` takes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Hotkey {
    modifiers: u32,
    key: u32,
}

pub const DEFAULT_HOTKEY: &str = "Alt+Space";

/// Named keys and their virtual-key codes. Letters, digits and F1–F24 are handled separately.
const NAMED_KEYS: &[(&str, u32)] = &[
    ("Space", 0x20),
    ("Tab", 0x09),
    ("Enter", 0x0D),
    ("PageUp", 0x21),
    ("PageDown", 0x22),
    ("End", 0x23),
    ("Home", 0x24),
    ("Insert", 0x2D),
    ("Delete", 0x2E),
    ("`", 0xC0),
];

fn key_from_name(name: &str) -> Option<u32> {
    if let &[c] = name.as_bytes()
        && c.is_ascii_alphanumeric()
    {
        return Some(u32::from(c.to_ascii_uppercase()));
    }
    if let Some(n) = name.strip_prefix(['F', 'f']).and_then(|n| n.parse::<u32>().ok())
        && (1..=24).contains(&n)
    {
        return Some(0x70 + n - 1);
    }
    NAMED_KEYS.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|&(_, vk)| vk)
}

fn is_function_key(key: u32) -> bool {
    (0x70..=0x87).contains(&key)
}

impl Hotkey {
    /// Parses text like `Alt+Space` or `Ctrl+Shift+K`. Only a function key may go without Ctrl,
    /// Alt or Win: any other key, alone or with just Shift, would stop typing in every other
    /// program.
    pub fn parse(text: &str) -> Result<Hotkey, String> {
        let mut modifiers = 0;
        let mut key = None;
        for part in text.split('+').map(str::trim) {
            let modifier = match part.to_ascii_lowercase().as_str() {
                "alt" => Some(MOD_ALT),
                "ctrl" | "control" => Some(MOD_CONTROL),
                "shift" => Some(MOD_SHIFT),
                "win" | "windows" => Some(MOD_WIN),
                _ => None,
            };
            if let Some(m) = modifier {
                modifiers |= m;
            } else if key.is_some() {
                return Err(format!("“{text}” names more than one key"));
            } else {
                key = Some(key_from_name(part).ok_or_else(|| format!("Unknown key “{part}”"))?);
            }
        }
        let key = key.ok_or_else(|| format!("“{text}” does not name a key"))?;
        if modifiers & !MOD_SHIFT == 0 && !is_function_key(key) {
            return Err("Add Ctrl, Alt or Win (only F1–F24 work without one)".into());
        }
        Ok(Hotkey { modifiers, key })
    }
}

impl fmt::Display for Hotkey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (bit, name) in [(MOD_CONTROL, "Ctrl"), (MOD_ALT, "Alt"), (MOD_SHIFT, "Shift"), (MOD_WIN, "Win")] {
            if self.modifiers & bit != 0 {
                write!(f, "{name}+")?;
            }
        }
        if let Some((name, _)) = NAMED_KEYS.iter().find(|&&(_, vk)| vk == self.key) {
            f.write_str(name)
        } else if is_function_key(self.key) {
            write!(f, "F{}", self.key - 0x70 + 1)
        } else {
            write!(f, "{}", char::from_u32(self.key).unwrap_or('?'))
        }
    }
}

/// What the hotkey thread tells the bar, which picks it up on its next frame.
#[derive(Default)]
pub struct BarSignals {
    /// Whether the bar is meant to be open. The hotkey toggles this rather than reading the
    /// window's visibility, which lags behind the asynchronous show and hide: a quick second press
    /// would see the window still hidden and open it again instead of closing it.
    shown: AtomicBool,
    /// The window is being shown: start afresh.
    open: AtomicBool,
    /// The bar should close itself. It has to be the bar's own thread that hides the window: only
    /// then does Windows pass the foreground on to the window the user was in before.
    close: AtomicBool,
}

/// What the bar has to do on its next frame: first close, then open.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct BarRequest {
    pub close: bool,
    pub open: bool,
}

impl BarSignals {
    /// Flips whether the bar is meant to be open, for the hotkey, and asks the bar to follow.
    /// Returns `true` if it is to open, when the caller shows the window.
    pub fn toggle(&self) -> bool {
        let open = !self.shown.fetch_xor(true, Ordering::AcqRel);
        // Before the caller shows the window, so the first frame the bar paints starts afresh.
        if open {
            self.open.store(true, Ordering::Release);
        } else {
            self.close.store(true, Ordering::Release);
        }
        open
    }

    /// The bar closed itself: the next press opens it.
    pub fn closed(&self) {
        self.shown.store(false, Ordering::Release);
    }

    /// Takes what was asked since the bar last looked. Presses that came in between cancel out:
    /// the bar opens again only if the last of them opened it.
    pub fn take(&self) -> BarRequest {
        let close = self.close.swap(false, Ordering::AcqRel);
        let open = self.open.swap(false, Ordering::AcqRel) && self.shown.load(Ordering::Acquire);
        BarRequest { close, open }
    }
}

/// What the background thread asks of the app.
pub enum Event {
    ShowMain,
    Quit,
    /// The result of registering the hotkey: `Err` holds the reason it does not work.
    HotkeyRegistered(Result<(), String>),
}

#[cfg(windows)]
pub use platform::{Background, defer_to_running_instance, finish_shutdown, focus_bar, hide_bar, show_bar};

/// Other platforms have no quick search: `start` fails, so the window just closes as usual.
#[cfg(not(windows))]
pub use stub::{Background, defer_to_running_instance, finish_shutdown, focus_bar, hide_bar, show_bar};

#[cfg(not(windows))]
mod stub {
    use super::{BarSignals, Event, Hotkey};
    use eframe::egui;
    use std::sync::Arc;

    pub struct Background {
        pub events: crossbeam_channel::Receiver<Event>,
    }

    impl Background {
        pub fn start(_hotkey: Hotkey, _ctx: egui::Context, _signals: Arc<BarSignals>) -> std::io::Result<Background> {
            Err(std::io::ErrorKind::Unsupported.into())
        }

        pub fn set_hotkey(&self, _hotkey: Hotkey) {}
    }

    pub fn defer_to_running_instance() -> bool {
        false
    }

    pub fn finish_shutdown() {}

    pub fn hide_bar() {}

    pub fn show_bar() {}

    pub fn focus_bar() -> bool {
        true
    }
}

#[cfg(windows)]
mod platform {
    use super::{BarSignals, Event, Hotkey};
    use crate::quick_bar;
    use crossbeam_channel::{Receiver, Sender, unbounded};
    use eframe::egui;
    use std::cell::{Cell, RefCell};
    use std::hash::{BuildHasher, DefaultHasher, Hash, Hasher, RandomState};
    use std::io;
    use std::rc::Rc;
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, GetLastError, HWND, LPARAM, LRESULT, RECT, WAIT_TIMEOUT, WPARAM,
    };
    use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromWindow};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Threading::{
        CreateMutexExW, GetCurrentProcessId, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW, SYNCHRONIZATION_SYNCHRONIZE, WaitForSingleObject,
    };
    use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{HOT_KEY_MODIFIERS, MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey};
    use windows_sys::Win32::UI::Shell::{
        NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_SETVERSION, NIN_SELECT, NINF_KEY, NOTIFYICON_VERSION_4,
        NOTIFYICONDATAW, Shell_NotifyIconW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AllowSetForegroundWindow, AppendMenuW, CW_USEDEFAULT, ChangeWindowMessageFilterEx, CreatePopupMenu, CreateWindowExW,
        DefWindowProcW, DestroyMenu, DestroyWindow, DispatchMessageW, FindWindowExW,
        GetForegroundWindow, GetMessageW, GetSystemMetrics, GetWindowRect, GetWindowThreadProcessId, HICON, IMAGE_ICON,
        IsWindowVisible, LR_SHARED, LoadImageW, MF_STRING, MSG, MSGFLT_ALLOW, PostMessageW, PostQuitMessage, RegisterClassW,
        RegisterWindowMessageW, SM_CXSMICON, SM_CYSMICON, SW_HIDE, SW_SHOWNORMAL, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOSIZE,
        SWP_NOZORDER, SetForegroundWindow, SetWindowPos, ShowWindowAsync, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu,
        TranslateMessage, WM_APP, WM_CLOSE, WM_CONTEXTMENU, WM_DESTROY, WM_HOTKEY, WM_NULL, WNDCLASSW, WS_OVERLAPPED,
    };

    const CLASS_NAME: &str = "AnythingBackgroundWindow";
    const HOTKEY_ID: i32 = 1;
    const TRAY_ID: u32 = 1;
    const WM_TRAY: u32 = WM_APP + 1;
    const WM_SET_HOTKEY: u32 = WM_APP + 2;
    const WM_SHOW_MAIN: u32 = WM_APP + 3;
    /// As in `shellapi.h`; `windows-sys` has only its two parts.
    const NIN_KEYSELECT: u32 = NIN_SELECT | NINF_KEY;
    /// `Background::drop`'s request to end the thread. It is not WM_CLOSE, which anyone can send:
    /// `taskkill` sends that to every top-level window, and it means "exit the program". The class
    /// name is no secret either, so `wparam` has to carry the thread's random `shutdown_cookie`.
    const WM_SHUTDOWN: u32 = WM_APP + 4;
    /// How long the next hotkey thread waits for the previous one to free the hotkey, and the end
    /// of `main` for the last one to remove the tray icon. A thread blocked on one of its windows
    /// would never finish.
    const SHUTDOWN_WAIT: Duration = Duration::from_secs(1);
    /// How long a second start waits for the background window of an instance that is running but
    /// has none: it may be just starting, or have quick search off and never get one.
    const INSTANCE_WAIT: Duration = Duration::from_secs(3);
    const MENU_OPEN: usize = 1;
    const MENU_SEARCH: usize = 2;
    const MENU_EXIT: usize = 3;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    /// The state of the background window, kept by the thread that owns it.
    struct State {
        ctx: egui::Context,
        events: Sender<Event>,
        next_hotkey: Arc<Mutex<Option<Hotkey>>>,
        signals: Arc<BarSignals>,
        registered: Cell<bool>,
        shutdown_cookie: usize,
        ending: Arc<Ending>,
    }

    /// How far a hotkey thread has got with ending. Dropping `Background` only asks the thread to
    /// end, since the UI would freeze while it waited; the next thread waits instead, before it
    /// registers the hotkey, and the end of `main` before the process takes the tray icon with it.
    #[derive(Default)]
    struct Ending {
        stage: Mutex<Stage>,
        changed: Condvar,
    }

    #[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
    enum Stage {
        #[default]
        Running,
        /// The window is being or has been destroyed, and its hotkey is free again.
        HotkeyReleased,
        /// The thread is done; the tray icon is gone.
        Ended,
    }

    impl Ending {
        fn reach(&self, stage: Stage) {
            let mut current = self.stage.lock().unwrap_or_else(|e| e.into_inner());
            *current = (*current).max(stage);
            self.changed.notify_all();
        }

        fn reached(&self, stage: Stage) -> bool {
            *self.stage.lock().unwrap_or_else(|e| e.into_inner()) >= stage
        }

        fn wait_for(&self, stage: Stage, timeout: Duration) {
            let current = self.stage.lock().unwrap_or_else(|e| e.into_inner());
            let _ = self.changed.wait_timeout_while(current, timeout, |current| *current < stage);
        }
    }

    /// The thread of the last `Background` dropped, until the next one has waited for it.
    static RETIRED: Mutex<Option<Arc<Ending>>> = Mutex::new(None);

    thread_local! {
        static STATE: RefCell<Option<Rc<State>>> = const { RefCell::new(None) };
        /// The `TaskbarCreated` message, apart from the state so that the window procedure can
        /// check every message for it without taking a reference to the state.
        static TASKBAR_CREATED: Cell<u32> = const { Cell::new(0) };
    }

    /// Runs `f` with the state, holding no borrow of it: Win32 calls made by `f` can re-enter the
    /// window procedure (showing a window sends this thread's windows activation messages).
    fn with_state(f: impl FnOnce(&State)) {
        let state = STATE.with_borrow(Option::clone);
        if let Some(state) = state {
            f(&state);
        }
    }

    impl State {
        fn send(&self, event: Event) {
            let _ = self.events.send(event);
            self.ctx.request_repaint();
        }

        fn register(&self, hwnd: HWND, hotkey: Hotkey) {
            // SAFETY: `hwnd` is the window this thread created; a hotkey that is not registered
            // only makes the unregister call fail, which is harmless.
            let registered = unsafe {
                if self.registered.get() {
                    UnregisterHotKey(hwnd, HOTKEY_ID);
                }
                RegisterHotKey(hwnd, HOTKEY_ID, hotkey.modifiers as HOT_KEY_MODIFIERS | MOD_NOREPEAT, hotkey.key) != 0
            };
            self.registered.set(registered);
            let result = if registered {
                Ok(())
            } else {
                Err(format!("{hotkey} is not available: {}", io::Error::last_os_error()))
            };
            self.send(Event::HotkeyRegistered(result));
        }

        fn toggle_bar(&self) {
            let Some(bar) = find_bar() else { return };
            // The main thread owns the bar, so everything here is asynchronous: a synchronous call
            // would wait for that thread to handle its messages, stalling this one while the UI is
            // busy. The requests are queued in order, so the window is placed before it shows. The
            // bar takes the foreground itself once it is on screen (`focus_bar`): here the show
            // has only been queued.
            if self.signals.toggle() {
                // SAFETY: plain Win32 calls on a window of this process; a window that has just
                // been destroyed only makes them fail.
                unsafe {
                    place_bar(bar);
                    ShowWindowAsync(bar, SW_SHOWNORMAL);
                }
            }
            self.ctx.request_repaint_of(quick_bar::viewport_id());
        }
    }

    /// The bar's window, found by title and checked to be ours: `eframe` does not hand out the
    /// handles of its secondary windows.
    fn find_bar() -> Option<HWND> {
        let title = wide(quick_bar::TITLE);
        let mut after: HWND = std::ptr::null_mut();
        loop {
            // SAFETY: `title` is NUL-terminated and outlives the call; `after` is null or a window
            // this loop was just given.
            let hwnd = unsafe { FindWindowExW(std::ptr::null_mut(), after, std::ptr::null(), title.as_ptr()) };
            if hwnd.is_null() {
                return None;
            }
            let mut pid = 0;
            // SAFETY: `pid` is a valid place to write the process id to.
            let same_process = unsafe {
                GetWindowThreadProcessId(hwnd, &mut pid);
                pid == GetCurrentProcessId()
            };
            if same_process {
                return Some(hwnd);
            }
            after = hwnd;
        }
    }

    /// Hides the bar, if it exists. The bar calls this while holding its own lock, so the window
    /// is hidden from the message loop rather than now: a synchronous call that made the event
    /// loop run the bar's UI again would wait for that lock forever. It is still the bar's thread
    /// that hides it, which is what returns the foreground to the previous window.
    pub fn hide_bar() {
        if let Some(bar) = find_bar() {
            // SAFETY: plain Win32 call on a window of this process.
            unsafe {
                ShowWindowAsync(bar, SW_HIDE);
            }
        }
    }

    /// Shows the bar again, after the bar's own thread has queued hiding it in the same frame:
    /// queued behind that, this undoes it where the hotkey thread's earlier show would not.
    pub fn show_bar() {
        if let Some(bar) = find_bar() {
            // SAFETY: plain Win32 call on a window of this process.
            unsafe {
                ShowWindowAsync(bar, SW_SHOWNORMAL);
            }
        }
    }

    /// Gives the bar the foreground, once it is on screen; `false` while it is not yet. Called on
    /// the bar's own thread, which owns the window, so the visibility it sees is current. The
    /// hotkey still lets this process take the foreground then.
    pub fn focus_bar() -> bool {
        let Some(bar) = find_bar() else { return true };
        // SAFETY: plain Win32 calls on a window of this process.
        unsafe {
            if IsWindowVisible(bar) == 0 {
                return false;
            }
            SetForegroundWindow(bar);
        }
        true
    }

    /// The left edge that centers a window of `width` pixels on the `left` to `right` edge of a
    /// monitor. `width` is measured at `window_dpi`; on a monitor with another scale the window
    /// is resized to keep its logical size.
    fn centered(left: i32, right: i32, width: i32, window_dpi: u32, monitor_dpi: u32) -> i32 {
        let width = i64::from(width) * i64::from(monitor_dpi) / i64::from(window_dpi.max(1));
        left + (right - left - width as i32) / 2
    }

    /// Centers the bar near the top of the monitor the user is working on.
    ///
    /// # Safety
    /// `bar` must be a window handle.
    unsafe fn place_bar(bar: HWND) {
        // SAFETY: both structs are zeroable and valid to write to; `cbSize` is set as required.
        unsafe {
            let monitor = MonitorFromWindow(GetForegroundWindow(), MONITOR_DEFAULTTOPRIMARY);
            let mut info: MONITORINFO = std::mem::zeroed();
            info.cbSize = size_of::<MONITORINFO>() as u32;
            let mut rect: RECT = std::mem::zeroed();
            if GetMonitorInfoW(monitor, &mut info) == 0 || GetWindowRect(bar, &mut rect) == 0 {
                return;
            }
            let work = info.rcWork;
            let window_dpi = GetDpiForWindow(bar);
            let (mut monitor_dpi, mut dpi_y) = (window_dpi, 0);
            GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut monitor_dpi, &mut dpi_y);
            let x = centered(work.left, work.right, rect.right - rect.left, window_dpi, monitor_dpi);
            let y = work.top + (work.bottom - work.top) / 5;
            let flags = SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS;
            SetWindowPos(bar, std::ptr::null_mut(), x, y, 0, 0, flags);
            // Arriving on a monitor with another scale sends the bar WM_DPICHANGED, and winit
            // resizes it and puts it where that message suggests. Queued behind that, this puts
            // the resized bar where it belongs.
            if monitor_dpi != window_dpi {
                SetWindowPos(bar, std::ptr::null_mut(), x, y, 0, 0, flags);
            }
        }
    }

    /// A filled-in `NOTIFYICONDATAW` for our icon.
    fn tray_data(hwnd: HWND) -> NOTIFYICONDATAW {
        // SAFETY: the struct is plain data, for which all zeroes is valid.
        let mut data: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = hwnd;
        data.uID = TRAY_ID;
        data
    }

    fn add_tray_icon(hwnd: HWND) {
        let mut data = tray_data(hwnd);
        // Version 4 icons (below) show the standard tooltip only with NIF_SHOWTIP.
        data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        data.uCallbackMessage = WM_TRAY;
        data.hIcon = small_icon();
        for (slot, unit) in data.szTip.iter_mut().zip("Anything".encode_utf16()) {
            *slot = unit;
        }
        // SAFETY: `data` is fully initialized for the flags it sets, and the version is the union
        // field NIM_SETVERSION reads. Without a taskbar the calls fail; the icon is added again when
        // the taskbar announces itself. Version 4 is what reports the keyboard's selections.
        unsafe {
            Shell_NotifyIconW(NIM_ADD, &data);
            data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            Shell_NotifyIconW(NIM_SETVERSION, &data);
        }
    }

    /// The small app icon; resource id 1 is the one `build.rs` embeds. Shared, so loading it again
    /// for every taskbar restart returns the same handle instead of leaking a new one.
    fn small_icon() -> HICON {
        // SAFETY: plain Win32 calls; a null result just leaves the tray icon blank.
        unsafe {
            let (cx, cy) = (GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON));
            LoadImageW(GetModuleHandleW(std::ptr::null()), 1 as _, IMAGE_ICON, cx, cy, LR_SHARED) as HICON
        }
    }

    /// The point a version-4 icon's `WM_CONTEXTMENU` carries in `wparam`: where the menu belongs,
    /// also when it was opened from the keyboard. Each coordinate is a signed 16-bit value, since
    /// monitors left of or above the primary one have negative coordinates.
    fn menu_anchor(wparam: WPARAM) -> (i32, i32) {
        (i32::from(wparam as u16 as i16), i32::from((wparam >> 16) as u16 as i16))
    }

    fn tray_menu(hwnd: HWND, (x, y): (i32, i32)) {
        let items = [(MENU_OPEN, "Open Anything"), (MENU_SEARCH, "Quick search"), (MENU_EXIT, "Exit")];
        // SAFETY: the strings outlive the calls that read them. Taking the foreground first is what
        // Windows requires for the menu to close when the user clicks elsewhere, and the posted
        // message is its documented companion. The menu is destroyed on this thread.
        let choice = unsafe {
            let menu = CreatePopupMenu();
            if menu.is_null() {
                return;
            }
            for (id, label) in items {
                AppendMenuW(menu, MF_STRING, id, wide(label).as_ptr());
            }
            SetForegroundWindow(hwnd);
            // Right-button tracking lets an item be chosen by releasing the right button.
            let flags = TPM_RETURNCMD | TPM_RIGHTBUTTON;
            let choice = TrackPopupMenu(menu, flags, x, y, 0, hwnd, std::ptr::null());
            PostMessageW(hwnd, WM_NULL, 0, 0);
            DestroyMenu(menu);
            choice as usize
        };
        // After the menu's message loop has ended, since that loop runs this window's procedure.
        with_state(|state| match choice {
            MENU_OPEN => state.send(Event::ShowMain),
            MENU_SEARCH => state.toggle_bar(),
            MENU_EXIT => state.send(Event::Quit),
            _ => {}
        });
    }

    unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        let taskbar_created = TASKBAR_CREATED.get();
        match msg {
            WM_HOTKEY => with_state(|state| state.toggle_bar()),
            // With icon version 4, the low word of `lparam` is the event.
            WM_TRAY => match lparam as u32 & 0xFFFF {
                NIN_SELECT | NIN_KEYSELECT => with_state(|state| state.send(Event::ShowMain)),
                WM_CONTEXTMENU => tray_menu(hwnd, menu_anchor(wparam)),
                _ => {}
            },
            // From outside, such as `taskkill`: exit properly, rather than losing this window and
            // leaving a process nobody can reach.
            WM_CLOSE => with_state(|state| state.send(Event::Quit)),
            WM_SHUTDOWN => with_state(|state| {
                if wparam == state.shutdown_cookie {
                    // SAFETY: `hwnd` is this thread's own window.
                    unsafe {
                        DestroyWindow(hwnd);
                    }
                }
            }),
            WM_SET_HOTKEY => with_state(|state| {
                let next = state.next_hotkey.lock().unwrap_or_else(|e| e.into_inner()).take();
                if let Some(hotkey) = next {
                    state.register(hwnd, hotkey);
                }
            }),
            WM_SHOW_MAIN => with_state(|state| state.send(Event::ShowMain)),
            WM_DESTROY => {
                // The hotkey goes first and explicitly: removing the icon waits for Explorer, and
                // the next thread has to be able to register the hotkey even if this one is still
                // stuck there when it stops waiting.
                // SAFETY: `hwnd` is the window being destroyed, which still exists here.
                // Unregistering a hotkey that is not registered only fails.
                unsafe {
                    UnregisterHotKey(hwnd, HOTKEY_ID);
                }
                with_state(|state| state.ending.reach(Stage::HotkeyReleased));
                // SAFETY: the window still exists here, and the data identifies the icon it added.
                unsafe {
                    Shell_NotifyIconW(NIM_DELETE, &tray_data(hwnd));
                    PostQuitMessage(0);
                }
            }
            _ if msg == taskbar_created && msg != 0 => add_tray_icon(hwnd),
            // SAFETY: forwards the arguments this procedure was called with.
            _ => return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
        0
    }

    /// Creates the hidden window. It is an ordinary top-level window, not a message-only one,
    /// because only top-level windows hear that the taskbar was restarted and can be found by
    /// `activate_instance`.
    fn create_window() -> io::Result<HWND> {
        let class = wide(CLASS_NAME);
        // SAFETY: the class name is NUL-terminated and outlives both calls; a class that is
        // already registered (the quick search was switched off and on) only fails to register.
        let hwnd = unsafe {
            let instance = GetModuleHandleW(std::ptr::null());
            let wc = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: instance,
                lpszClassName: class.as_ptr(),
                ..std::mem::zeroed()
            };
            RegisterClassW(&wc);
            CreateWindowExW(
                0,
                class.as_ptr(),
                class.as_ptr(),
                WS_OVERLAPPED,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                instance,
                std::ptr::null(),
            )
        };
        if hwnd.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the name is NUL-terminated and outlives the call.
        let taskbar_created = unsafe { RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()) };
        TASKBAR_CREATED.set(taskbar_created);
        // Lets a second start and Explorer reach an instance running as administrator. These
        // messages only show the window and add the icon again after Explorer restarted; Windows
        // blocks the others from programs with fewer rights.
        for message in [WM_SHOW_MAIN, taskbar_created] {
            // SAFETY: `hwnd` is the window just created; the extra-information pointer may be null.
            unsafe {
                ChangeWindowMessageFilterEx(hwnd, message, MSGFLT_ALLOW, std::ptr::null_mut());
            }
        }
        Ok(hwnd)
    }

    /// The background window and its thread. Dropping it removes the hotkey and the tray icon.
    pub struct Background {
        /// The window handle as a number: it is only passed to `PostMessageW`, which any thread
        /// may call, also with a window that no longer exists.
        hwnd: isize,
        next_hotkey: Arc<Mutex<Option<Hotkey>>>,
        /// What `WM_SHUTDOWN` has to carry to be obeyed.
        shutdown_cookie: usize,
        /// Disconnects if the thread ever ends without being asked to.
        pub events: Receiver<Event>,
        ending: Arc<Ending>,
    }

    impl Background {
        pub fn start(hotkey: Hotkey, ctx: egui::Context, signals: Arc<BarSignals>) -> io::Result<Background> {
            let (events_tx, events) = unbounded();
            let next_hotkey = Arc::new(Mutex::new(None));
            let next_hotkey_thread = Arc::clone(&next_hotkey);
            // `RandomState` is keyed from the system's random generator, so hashing anything with
            // it gives a number other processes cannot guess.
            let shutdown_cookie = RandomState::new().hash_one(()) as usize;
            let (started_tx, started) = std::sync::mpsc::channel();
            let ending = Arc::new(Ending::default());
            let ending_thread = Arc::clone(&ending);
            // The previous thread may still hold the hotkey; this one waits for it to let go.
            let previous = RETIRED.lock().unwrap_or_else(|e| e.into_inner()).take();
            std::thread::Builder::new().name("hotkey and tray".into()).spawn(move || {
                let hwnd = match create_window() {
                    Ok(hwnd) => hwnd,
                    Err(e) => {
                        // Still to be waited for, by the next start or the end of `main`. The UI
                        // thread waits for `started` meanwhile, so nothing else can be retired.
                        *RETIRED.lock().unwrap_or_else(|e| e.into_inner()) = previous;
                        let _ = started_tx.send(Err(e));
                        return;
                    }
                };
                // The app only notices that the thread has ended when it next runs its logic, which
                // a hidden window does not do unless asked to.
                let wake = ctx.clone();
                let state = Rc::new(State {
                    ctx,
                    events: events_tx,
                    next_hotkey: next_hotkey_thread,
                    signals,
                    registered: Cell::new(false),
                    shutdown_cookie,
                    ending: Arc::clone(&ending_thread),
                });
                STATE.set(Some(Rc::clone(&state)));
                // Before waiting for the previous thread, registering the hotkey and adding the
                // icon: the caller is the UI thread, and adding the icon waits for Explorer, which
                // can take seconds while the taskbar restarts. The hotkey's outcome is an event.
                let _ = started_tx.send(Ok(hwnd as isize));
                if let Some(previous) = previous {
                    previous.wait_for(Stage::HotkeyReleased, SHUTDOWN_WAIT);
                }
                state.register(hwnd, hotkey);
                drop(state);
                add_tray_icon(hwnd);

                // SAFETY: the standard message loop; `msg` is zeroable and written by `GetMessageW`
                // before it is read. The loop ends with the window (`PostQuitMessage`), or when the
                // call fails.
                unsafe {
                    let mut msg: MSG = std::mem::zeroed();
                    while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
                // Before the state goes, which disconnects `events`: an app that sees that drops
                // `Background`, which must then know that the window has gone.
                ending_thread.reach(Stage::Ended);
                STATE.set(None);
                wake.request_repaint();
            })?;
            let hwnd = started.recv().map_err(|_| io::Error::other("the hotkey thread stopped"))??;
            Ok(Background { hwnd, next_hotkey, shutdown_cookie, events, ending })
        }

        /// Replaces the hotkey. The outcome arrives as `Event::HotkeyRegistered`.
        pub fn set_hotkey(&self, hotkey: Hotkey) {
            *self.next_hotkey.lock().unwrap_or_else(|e| e.into_inner()) = Some(hotkey);
            // SAFETY: posting to a window that no longer exists fails harmlessly.
            unsafe {
                PostMessageW(self.hwnd as HWND, WM_SET_HOTKEY, 0, 0);
            }
        }
    }

    impl Drop for Background {
        fn drop(&mut self) {
            // A window that has been destroyed may since have given its handle to another
            // program's window: only a thread whose window still exists is asked to stop.
            if !self.ending.reached(Stage::HotkeyReleased) {
                // SAFETY: posting to a window that no longer exists fails harmlessly.
                unsafe {
                    PostMessageW(self.hwnd as HWND, WM_SHUTDOWN, self.shutdown_cookie, 0);
                }
            }
            *RETIRED.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&self.ending));
        }
    }

    /// Gives the thread of the last `Background` dropped a moment to remove its tray icon, which
    /// Windows otherwise only notices is dead when the pointer crosses it. For the end of `main`,
    /// when no window is left to freeze.
    pub fn finish_shutdown() {
        let retired = RETIRED.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(retired) = retired {
            retired.wait_for(Stage::Ended, SHUTDOWN_WAIT);
        }
    }

    /// The full Win32 path of a process's executable, or `None` if it cannot be read.
    fn process_image(pid: u32) -> Option<String> {
        let mut path = vec![0u16; 32_768];
        let mut len = path.len() as u32;
        // SAFETY: `len` is the buffer's length in characters, which the call replaces with the
        // length it wrote; the handle is checked before use and closed after it. Limited query
        // access is granted for elevated processes too.
        let ok = unsafe {
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if process.is_null() {
                return None;
            }
            let ok = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, path.as_mut_ptr(), &mut len) != 0;
            CloseHandle(process);
            ok
        };
        ok.then(|| String::from_utf16_lossy(&path[..len as usize]))
    }

    /// If Anything is already running, asks it to show its window and returns `true`. Otherwise a
    /// second start would quietly load every index a second time.
    ///
    /// The window to ask exists only once the other instance has started up, so each instance
    /// first takes a mutex that tells the next one to wait for that window. When none appears
    /// (quick search is off there), this instance starts after all. An instance that is just
    /// exiting frees the mutex, and this one takes over at once.
    ///
    /// For the main thread: it owns the mutex, which is free again when the thread ends.
    pub fn defer_to_running_instance() -> bool {
        // SAFETY: plain Win32 call.
        let own_pid = unsafe { GetCurrentProcessId() };
        // Paths compare without case, as the file system does: a shortcut and a command line
        // may spell the same executable differently.
        let Some(own_image) = process_image(own_pid).map(|image| image.to_lowercase()) else { return false };
        let mutex = instance_mutex_name(&own_image);
        let start = Instant::now();
        loop {
            if activate_instance(own_pid, &own_image) {
                return true;
            }
            if take_instance_mutex(&mutex) || start.elapsed() >= INSTANCE_WAIT {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// The mutex of the instances running `image`, a lowercase path. Hashed, because the names of
    /// kernel objects may not contain `\`. `Local\` is the user's session: an instance in another
    /// one has its own window there.
    fn instance_mutex_name(image: &str) -> String {
        let mut hasher = DefaultHasher::new();
        image.hash(&mut hasher);
        format!(r"Local\Anything-{:016x}", hasher.finish())
    }

    /// Takes the mutex `name` for this thread until it ends; `false` if another instance has it.
    fn take_instance_mutex(name: &str) -> bool {
        let name = wide(name);
        // SAFETY: `name` is NUL-terminated and outlives the call; default security. The handle is
        // checked before use. When the mutex is taken it stays open, so that the mutex exists for
        // as long as the process does; otherwise it is closed here.
        unsafe {
            // Only the right to wait, which an instance running as administrator grants others.
            let mutex = CreateMutexExW(std::ptr::null(), name.as_ptr(), 0, SYNCHRONIZATION_SYNCHRONIZE);
            if mutex.is_null() {
                // Access denied: it exists, and belongs to an instance with more rights. After
                // any other error there is no telling, and starting is better than refusing to.
                return GetLastError() != ERROR_ACCESS_DENIED;
            }
            // An instance that ended without releasing it (they all do) leaves it abandoned, which
            // hands it over just the same.
            if WaitForSingleObject(mutex, 0) != WAIT_TIMEOUT {
                return true;
            }
            CloseHandle(mutex);
        }
        false
    }

    /// Asks an instance of `own_image` (a lowercase path) that has its background window to show
    /// the main window; `false` if there is none.
    ///
    /// The class name is no secret, so a window of that class only counts if it belongs to a
    /// process running this same executable; anything else would make every start exit at once.
    fn activate_instance(own_pid: u32, own_image: &str) -> bool {
        let class = wide(CLASS_NAME);
        let mut after: HWND = std::ptr::null_mut();
        loop {
            // SAFETY: `class` is NUL-terminated and outlives the call; `after` is null or a window
            // this loop was just given.
            let hwnd = unsafe { FindWindowExW(std::ptr::null_mut(), after, class.as_ptr(), std::ptr::null()) };
            if hwnd.is_null() {
                return false;
            }
            let mut pid = 0;
            // SAFETY: `pid` is a valid place to write the process id to.
            unsafe {
                GetWindowThreadProcessId(hwnd, &mut pid);
            }
            if pid != own_pid && process_image(pid).is_some_and(|image| image.to_lowercase() == own_image) {
                // SAFETY: plain Win32 calls; they fail harmlessly if the window has gone meanwhile.
                // We were just started by the user, so we may pass the foreground on.
                return unsafe {
                    AllowSetForegroundWindow(pid);
                    PostMessageW(hwnd, WM_SHOW_MAIN, 0, 0) != 0
                };
            }
            after = hwnd;
        }
    }

    #[cfg(test)]
    mod tests {
        use super::{centered, instance_mutex_name, menu_anchor, take_instance_mutex};
        use std::sync::mpsc;

        /// Two quick starts both used to find no window and became two full instances. The second
        /// now sees the first one's mutex from the start, and gets it when the first has ended.
        #[test]
        fn only_one_instance_holds_the_mutex() {
            // Backslashes after the prefix are refused by Windows, and every start would go ahead.
            let name = instance_mutex_name(&format!(r"c:\apps\test {}\anything.exe", std::process::id()));
            let (taken_tx, taken) = mpsc::channel();
            let (end, ended) = mpsc::channel::<()>();
            let first_name = name.clone();
            // The mutex belongs to a thread, which stands in for the first instance's process.
            let first = std::thread::spawn(move || {
                taken_tx.send(take_instance_mutex(&first_name)).unwrap();
                let _ = ended.recv();
            });
            assert!(taken.recv().unwrap());
            assert!(!take_instance_mutex(&name));
            drop(end);
            first.join().unwrap();
            assert!(take_instance_mutex(&name));
        }

        /// The width used to be taken as it was on the previous monitor, so the bar opened off
        /// center on a monitor with another scale.
        #[test]
        fn the_bar_is_centered_at_the_scale_of_its_monitor() {
            assert_eq!(centered(0, 1920, 640, 96, 96), 640);
            // From a 100% monitor to a 4K one at 150% right of it: 640 pixels become 960.
            assert_eq!(centered(1920, 5760, 640, 96, 144), 1920 + (3840 - 960) / 2);
            // And back, to one left of the primary monitor.
            assert_eq!(centered(-1920, 0, 960, 144, 96), -1280);
        }

        #[test]
        fn the_menu_anchor_reads_signed_coordinates() {
            assert_eq!(menu_anchor(0x0258_0320), (800, 600));
            // A monitor left of and above the primary one.
            assert_eq!(menu_anchor(0xFF38_FC18), (-1000, -200));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_formats_combinations() {
        for (text, shown) in [
            ("Alt+Space", "Alt+Space"),
            ("ctrl+shift+k", "Ctrl+Shift+K"),
            (" Win + F3 ", "Win+F3"),
            ("shift+control+7", "Ctrl+Shift+7"),
            ("F13", "F13"),
            ("Alt+`", "Alt+`"),
            ("Ctrl+pageup", "Ctrl+PageUp"),
        ] {
            assert_eq!(Hotkey::parse(text).unwrap().to_string(), shown);
        }
    }

    #[test]
    fn maps_to_virtual_key_codes() {
        assert_eq!(Hotkey::parse("Alt+Space").unwrap(), Hotkey { modifiers: MOD_ALT, key: 0x20 });
        assert_eq!(Hotkey::parse("Ctrl+a").unwrap(), Hotkey { modifiers: MOD_CONTROL, key: 0x41 });
        assert_eq!(Hotkey::parse("Win+F24").unwrap(), Hotkey { modifiers: MOD_WIN, key: 0x87 });
    }

    #[test]
    fn rejects_what_cannot_be_a_hotkey() {
        for text in ["", "Alt", "Ctrl+Alt", "Space", "k", "Alt+Nope", "Alt+K+L", "Alt+F25", "Alt+F0"] {
            assert!(Hotkey::parse(text).is_err(), "{text}");
        }
    }

    /// Shift alone only changes what a key types, so registering such a hotkey would take capitals,
    /// `&` and `?` away from every other program.
    #[test]
    fn shift_alone_only_goes_with_a_function_key() {
        for text in ["Shift+A", "Shift+Space", "Shift+7", "Shift+Enter", "Shift+`"] {
            assert!(Hotkey::parse(text).is_err(), "{text}");
        }
        assert_eq!(Hotkey::parse("Shift+F5").unwrap(), Hotkey { modifiers: MOD_SHIFT, key: 0x74 });
        assert!(Hotkey::parse("Shift+Alt+A").is_ok());
    }

    #[test]
    fn the_default_is_valid() {
        assert_eq!(Hotkey::parse(DEFAULT_HOTKEY).unwrap().to_string(), DEFAULT_HOTKEY);
    }

    /// A second press before the bar has even shown closes it, whatever the window's visibility.
    #[test]
    fn a_quick_second_press_closes_the_bar_again() {
        let signals = BarSignals::default();
        assert!(signals.toggle());
        assert!(!signals.toggle());
        assert_eq!(signals.take(), BarRequest { close: true, open: false });
    }

    #[test]
    fn closing_and_reopening_before_the_bar_looks_reopens_it() {
        let signals = BarSignals::default();
        signals.toggle();
        signals.take();
        assert!(!signals.toggle());
        assert!(signals.toggle());
        assert_eq!(signals.take(), BarRequest { close: true, open: true });
    }

    #[test]
    fn after_closing_itself_the_bar_opens_on_the_next_press() {
        let signals = BarSignals::default();
        signals.toggle();
        signals.take();
        signals.closed();
        assert!(signals.toggle());
        assert_eq!(signals.take(), BarRequest { close: false, open: true });
    }
}

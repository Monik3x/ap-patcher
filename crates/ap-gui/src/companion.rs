//! Launcher companion: a frameless patcher bar docked beside the official Yostar launcher window.
//!
//! The launcher is only observed (window rect, visibility, foreground state); it is never
//! injected into, re-parented, or modified. Geometry and visibility decisions are pure functions
//! of those observations so they are unit-tested on every platform; the Win32 calls that observe
//! the launcher and move our own window live in the `win` module.

use std::time::Duration;

/// `AZUPRO_JP_Gamelauncher.exe` draws its card inside a transparent 10-DIP shadow margin, so its
/// window rect is 20 DIP larger than the visible `1280x734` (or `710x530` updater) card.
pub const LAUNCHER_SHADOW_INSET_DIP: f32 = 10.0;
pub const BAR_HEIGHT_DIP: f32 = 44.0;
pub const BAR_MIN_WIDTH_DIP: f32 = 520.0;
pub const BAR_GAP_DIP: f32 = 4.0;
pub const SCREEN_MARGIN_DIP: f32 = 16.0;
pub const EXPANDED_WIDTH_DIP: f32 = 880.0;
pub const EXPANDED_HEIGHT_DIP: f32 = 660.0;
/// How long an attached companion waits for the launcher to appear before giving up.
pub const STARTUP_GRACE: Duration = Duration::from_secs(30);

pub const RUN_VALUE_NAME: &str = "AzurPromiliaPatcherWatcher";
pub const WATCHER_MUTEX_NAME: &str = r"Local\ap-patcher-watcher-v1";
pub const WATCHER_STOP_EVENT_NAME: &str = r"Local\ap-patcher-watcher-stop-v1";
pub const COMPANION_MUTEX_NAME: &str = r"Local\ap-patcher-companion-v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RectI {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl RectI {
    pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    pub const fn from_xywh(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self::new(x, y, x + w, y + h)
    }

    pub const fn width(&self) -> i32 {
        self.right - self.left
    }

    pub const fn height(&self) -> i32 {
        self.bottom - self.top
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DockView {
    #[default]
    Bar,
    Expanded,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LauncherObservation {
    NotFound,
    HiddenOrMinimized {
        pid: u32,
    },
    Visible {
        pid: u32,
        rect: RectI,
        work_area: RectI,
        dpi_scale: f32,
        launcher_is_foreground: bool,
        game_is_foreground: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockCommand {
    Hide,
    ShowAt { rect: RectI, topmost: bool },
    CloseCompanion,
}

fn px(dip: f32, scale: f32) -> i32 {
    (dip * scale).round() as i32
}

/// Clamp a span of `len` starting at `start` into `[lo, hi]`, preferring `lo` when it cannot fit.
fn clamp_start(start: i32, len: i32, lo: i32, hi: i32) -> i32 {
    start.min(hi - len).max(lo)
}

/// Physical-pixel rect for our window given the launcher's window rect and its monitor work area.
pub fn compute_dock_rect(
    view: DockView,
    launcher_rect: RectI,
    work_area: RectI,
    dpi_scale: f32,
) -> RectI {
    let scale = if dpi_scale.is_finite() && dpi_scale > 0.0 {
        dpi_scale
    } else {
        1.0
    };
    let inset = px(LAUNCHER_SHADOW_INSET_DIP, scale);
    let visible = RectI::new(
        launcher_rect.left + inset,
        launcher_rect.top + inset,
        launcher_rect.right - inset,
        launcher_rect.bottom - inset,
    );
    let margin = px(SCREEN_MARGIN_DIP, scale);
    let center_x = visible.left + visible.width() / 2;

    let bar_h = px(BAR_HEIGHT_DIP, scale);
    let gap = px(BAR_GAP_DIP, scale);
    let min_w = px(BAR_MIN_WIDTH_DIP, scale);
    let max_w = visible.width().min(work_area.width() - margin);
    let bar_w = if max_w >= min_w {
        max_w
    } else {
        min_w.min(work_area.width())
    };
    let bar_x = clamp_start(center_x - bar_w / 2, bar_w, work_area.left, work_area.right);
    let above = visible.top - bar_h - gap;
    let below = visible.bottom + gap;
    let bar_y = if above >= work_area.top {
        above
    } else if below + bar_h <= work_area.bottom {
        below
    } else {
        work_area.top
    };

    match view {
        DockView::Bar => RectI::from_xywh(bar_x, bar_y, bar_w, bar_h),
        DockView::Expanded => {
            let w = px(EXPANDED_WIDTH_DIP, scale).min(work_area.width() - margin);
            let h = px(EXPANDED_HEIGHT_DIP, scale).min(work_area.height() - margin);
            let x = clamp_start(center_x - w / 2, w, work_area.left, work_area.right);
            let y = clamp_start(bar_y, h, work_area.top, work_area.bottom);
            RectI::from_xywh(x, y, w, h)
        }
    }
}

/// Decides how our window follows the launcher, emitting only commands that change something.
#[derive(Debug, Clone, PartialEq)]
pub struct CompanionTracker {
    pub attached: bool,
    pub view: DockView,
    pub seen_launcher: bool,
    pub grace_deadline_passed: bool,
    /// Last applied `(rect, topmost, visible)`.
    pub last_applied: Option<(RectI, bool, bool)>,
}

impl CompanionTracker {
    pub fn new(view: DockView) -> Self {
        Self {
            attached: false,
            view,
            seen_launcher: false,
            grace_deadline_passed: false,
            last_applied: None,
        }
    }

    /// `busy` keeps a running task's progress on screen when the launcher hides; `elapsed` is the
    /// time since the companion started.
    pub fn decide(
        &mut self,
        observation: LauncherObservation,
        busy: bool,
        own_is_foreground: bool,
        elapsed: Duration,
    ) -> Option<DockCommand> {
        if elapsed >= STARTUP_GRACE {
            self.grace_deadline_passed = true;
        }
        match observation {
            LauncherObservation::NotFound => {
                self.attached = false;
                // The launcher exited after we saw it, or never appeared and nobody is using the
                // companion. The caller routes this through the normal close path, which waits
                // for a running task to finish.
                let gave_up = self.grace_deadline_passed && !busy && self.view == DockView::Bar;
                (self.seen_launcher || gave_up).then_some(DockCommand::CloseCompanion)
            }
            LauncherObservation::HiddenOrMinimized { .. } => {
                self.seen_launcher = true;
                self.attached = false;
                if busy || matches!(self.last_applied, Some((_, _, false))) {
                    return None;
                }
                let (rect, topmost) = self
                    .last_applied
                    .map(|(r, t, _)| (r, t))
                    .unwrap_or_default();
                self.last_applied = Some((rect, topmost, false));
                Some(DockCommand::Hide)
            }
            LauncherObservation::Visible {
                rect,
                work_area,
                dpi_scale,
                launcher_is_foreground,
                game_is_foreground,
                ..
            } => {
                self.seen_launcher = true;
                if game_is_foreground && !busy {
                    self.attached = false;
                    if matches!(self.last_applied, Some((_, _, false))) {
                        return None;
                    }
                    let (prev_rect, prev_topmost) = self
                        .last_applied
                        .map(|(r, t, _)| (r, t))
                        .unwrap_or_default();
                    self.last_applied = Some((prev_rect, prev_topmost, false));
                    return Some(DockCommand::Hide);
                }
                self.attached = !game_is_foreground;
                let topmost = if game_is_foreground {
                    own_is_foreground
                } else {
                    launcher_is_foreground || own_is_foreground
                };
                let rect = compute_dock_rect(self.view, rect, work_area, dpi_scale);
                let next = (rect, topmost, true);
                if self.last_applied == Some(next) {
                    return None;
                }
                self.last_applied = Some(next);
                Some(DockCommand::ShowAt { rect, topmost })
            }
        }
    }
}

/// Start a new process of this executable with `args`.
pub fn spawn_self(args: &[&str]) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot locate executable: {e}"))?;
    spawn_exe(&exe, args)
}

pub fn spawn_exe(exe: &std::path::Path, args: &[&str]) -> Result<(), String> {
    std::process::Command::new(exe)
        .args(args)
        .spawn()
        .map(drop)
        .map_err(|e| format!("cannot start {}: {e}", exe.display()))
}

#[cfg(windows)]
pub use win::{
    acquire_companion_instance, find_launcher_window, is_startup_watcher_enabled,
    launch_yostar_launcher, restart_background_watcher, run_background_watcher,
    set_startup_watcher_enabled, spawn_dock_thread,
};

#[cfg(windows)]
mod win {
    use super::*;
    use ap_core::settings::{GAME_EXE_NAME, LAUNCHER_EXE_NAME};
    use std::collections::HashMap;
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Instant;
    use windows_sys::Win32::Foundation::{
        CloseHandle, BOOL, FALSE, HANDLE, HWND, LPARAM, RECT, TRUE, WAIT_ABANDONED, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    use windows_sys::Win32::Security::TOKEN_QUERY;
    use windows_sys::Win32::System::Threading::{
        CreateEventW, CreateMutexW, GetExitCodeProcess, OpenEventW, OpenMutexW, OpenProcess,
        OpenProcessToken, QueryFullProcessImageNameW, ReleaseMutex, ResetEvent, SetEvent,
        WaitForMultipleObjects, WaitForSingleObject, EVENT_MODIFY_STATE, INFINITE,
        PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows_sys::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
    use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, EnumWindows, GetForegroundWindow, GetWindow, GetWindowLongPtrW,
        GetWindowPlacement, GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindow,
        IsWindowVisible, MsgWaitForMultipleObjects, PeekMessageW, SetWindowPos, ShowWindowAsync,
        EVENT_OBJECT_LOCATIONCHANGE, EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND,
        EVENT_SYSTEM_MINIMIZESTART, GWL_EXSTYLE, GW_OWNER, HWND_BOTTOM, HWND_NOTOPMOST,
        HWND_TOPMOST, MSG, PM_REMOVE, QS_ALLINPUT, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE,
        SWP_NOSIZE, SW_HIDE, SW_SHOWNOACTIVATE, SW_SHOWNORMAL, WINDOWPLACEMENT,
        WINEVENT_OUTOFCONTEXT, WS_EX_TOPMOST,
    };

    const SYNCHRONIZE: u32 = 0x0010_0000;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const STILL_ACTIVE: u32 = 259;
    const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const INSTANCE_WAIT_MS: u32 = 5000;
    const WATCHER_POLL_MS: u32 = 1500;
    const DOCK_POLL_MS: u32 = 50;
    const ENUM_REFRESH_INTERVAL: Duration = Duration::from_secs(1);

    fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
        s.as_ref().encode_wide().chain(Some(0)).collect()
    }

    fn rect_of(r: RECT) -> RectI {
        RectI::new(r.left, r.top, r.right, r.bottom)
    }

    fn window_pid(hwnd: HWND) -> u32 {
        let mut pid = 0u32;
        // SAFETY: `pid` is a valid out pointer; an invalid `hwnd` just yields 0.
        unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
        pid
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum ProcessKind {
        Other,
        Launcher,
        Game,
    }

    fn classify_process(pid: u32) -> ProcessKind {
        // SAFETY: the handle is checked for null and closed below; the buffer length is passed
        // in and updated by the call.
        unsafe {
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid);
            if process.is_null() {
                return ProcessKind::Other;
            }
            let mut buf = [0u16; 1024];
            let mut len = buf.len() as u32;
            let ok =
                QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len);
            CloseHandle(process);
            if ok == 0 {
                return ProcessKind::Other;
            }
            let path = String::from_utf16_lossy(&buf[..len as usize]);
            let name = path.rsplit(['\\', '/']).next().unwrap_or(&path);
            if name.eq_ignore_ascii_case(LAUNCHER_EXE_NAME) {
                ProcessKind::Launcher
            } else if name.eq_ignore_ascii_case(GAME_EXE_NAME) {
                ProcessKind::Game
            } else {
                ProcessKind::Other
            }
        }
    }

    /// True if our unelevated process can position its window relative to `hwnd` without UIPI
    /// silently rejecting `SetWindowPos(own, hwnd, ...)` or promoting us back to topmost.
    fn can_zorder_behind(hwnd: HWND) -> bool {
        if hwnd.is_null() {
            return false;
        }
        // SAFETY: read-only style and token queries; all opened handles are closed below.
        unsafe {
            if (GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST) != 0 {
                return false;
            }
            let pid = window_pid(hwnd);
            if pid == 0 {
                return false;
            }
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid);
            if process.is_null() {
                return false;
            }
            let mut token: HANDLE = std::ptr::null_mut();
            let accessible = OpenProcessToken(process, TOKEN_QUERY, &mut token) != 0;
            if accessible && !token.is_null() {
                CloseHandle(token);
            }
            CloseHandle(process);
            accessible
        }
    }

    fn process_alive(pid: u32) -> bool {
        // SAFETY: the handle is checked for null and closed below; `code` is a valid out pointer.
        unsafe {
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid);
            if process.is_null() {
                return false;
            }
            let mut code = 0u32;
            let ok = GetExitCodeProcess(process, &mut code);
            CloseHandle(process);
            ok != 0 && code == STILL_ACTIVE
        }
    }

    struct Candidate {
        hwnd: HWND,
        pid: u32,
        shown: bool,
        area: i64,
    }

    /// Enumerates top-level windows, caching per-PID image checks and the active launcher HWND so
    /// WinEvent drag updates avoid repeated `EnumWindows` scans while still tracking process exit.
    #[derive(Default)]
    struct LauncherProbe {
        kinds: HashMap<u32, ProcessKind>,
        last_pid: Option<u32>,
        last_hwnd: Option<HWND>,
        last_enum: Option<Instant>,
        polls: u32,
    }

    struct EnumState<'a> {
        probe: &'a mut LauncherProbe,
        best: Option<Candidate>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` is the `EnumState` passed by `LauncherProbe::observe`, alive for the
        // duration of the synchronous `EnumWindows` call.
        let state = unsafe { &mut *(lparam as *mut EnumState<'_>) };
        // SAFETY: plain queries on a window handle supplied by EnumWindows.
        unsafe {
            if !GetWindow(hwnd, GW_OWNER).is_null() {
                return TRUE;
            }
            let pid = window_pid(hwnd);
            if pid == 0 || state.probe.kind_of(pid) != ProcessKind::Launcher {
                return TRUE;
            }
            let iconic = IsIconic(hwnd) != 0;
            let mut rect: RECT = std::mem::zeroed();
            if iconic {
                let mut placement: WINDOWPLACEMENT = std::mem::zeroed();
                placement.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
                if GetWindowPlacement(hwnd, &mut placement) == 0 {
                    return TRUE;
                }
                rect = placement.rcNormalPosition;
            } else if GetWindowRect(hwnd, &mut rect) == 0 {
                return TRUE;
            }
            let r = rect_of(rect);
            if r.width() < 400 || r.height() < 300 {
                return TRUE;
            }
            let candidate = Candidate {
                hwnd,
                pid,
                shown: !iconic && IsWindowVisible(hwnd) != 0,
                area: i64::from(r.width()) * i64::from(r.height()),
            };
            let better = state
                .best
                .as_ref()
                .is_none_or(|b| (candidate.shown, candidate.area) > (b.shown, b.area));
            if better {
                state.best = Some(candidate);
            }
        }
        TRUE
    }

    impl LauncherProbe {
        fn kind_of(&mut self, pid: u32) -> ProcessKind {
            *self
                .kinds
                .entry(pid)
                .or_insert_with(|| classify_process(pid))
        }

        fn observe_hwnd(&mut self, hwnd: HWND, pid: u32) -> Option<LauncherObservation> {
            // SAFETY: read-only Win32 queries on a validated top-level window handle.
            unsafe {
                if IsWindow(hwnd) == 0 || window_pid(hwnd) != pid {
                    return None;
                }
                if IsIconic(hwnd) != 0 {
                    return Some(LauncherObservation::HiddenOrMinimized { pid });
                }
                if IsWindowVisible(hwnd) == 0 {
                    return None;
                }
                let mut rect: RECT = std::mem::zeroed();
                if GetWindowRect(hwnd, &mut rect) == 0 {
                    return None;
                }
                let r = rect_of(rect);
                if r.width() < 400 || r.height() < 300 {
                    return None;
                }
                let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
                let mut info: MONITORINFO = std::mem::zeroed();
                info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
                let work_area = if GetMonitorInfoW(monitor, &mut info) != 0 {
                    rect_of(info.rcWork)
                } else {
                    r
                };
                let dpi = match GetDpiForWindow(hwnd) {
                    0 => 96,
                    d => d,
                };
                let foreground = GetForegroundWindow();
                let fg_pid = if foreground.is_null() {
                    0
                } else {
                    window_pid(foreground)
                };
                let launcher_is_foreground = fg_pid != 0 && fg_pid == pid;
                let game_is_foreground = fg_pid != 0
                    && !launcher_is_foreground
                    && self.kind_of(fg_pid) == ProcessKind::Game;
                Some(LauncherObservation::Visible {
                    pid,
                    rect: r,
                    work_area,
                    dpi_scale: dpi as f32 / 96.0,
                    launcher_is_foreground,
                    game_is_foreground,
                })
            }
        }

        fn observe(&mut self) -> LauncherObservation {
            self.polls = self.polls.wrapping_add(1);
            if self.polls.is_multiple_of(400) {
                self.kinds.clear();
            }
            let enum_fresh = self
                .last_enum
                .is_some_and(|t| t.elapsed() < ENUM_REFRESH_INTERVAL);
            if enum_fresh {
                if let (Some(hwnd), Some(pid)) = (self.last_hwnd, self.last_pid) {
                    if let Some(obs) = self.observe_hwnd(hwnd, pid) {
                        return obs;
                    }
                    self.last_hwnd = None;
                }
            }

            self.last_enum = Some(Instant::now());
            let mut state = EnumState {
                probe: self,
                best: None,
            };
            // SAFETY: `enum_proc` only dereferences `lparam` as the `EnumState` above.
            unsafe { EnumWindows(Some(enum_proc), &mut state as *mut EnumState<'_> as LPARAM) };
            let Some(best) = state.best else {
                self.last_hwnd = None;
                if let Some(pid) = self.last_pid {
                    if process_alive(pid) {
                        return LauncherObservation::HiddenOrMinimized { pid };
                    }
                    self.last_pid = None;
                }
                return LauncherObservation::NotFound;
            };
            self.last_pid = Some(best.pid);
            self.last_hwnd = Some(best.hwnd);
            if !best.shown {
                return LauncherObservation::HiddenOrMinimized { pid: best.pid };
            }
            if let Some(obs) = self.observe_hwnd(best.hwnd, best.pid) {
                return obs;
            }
            self.last_hwnd = None;
            if process_alive(best.pid) {
                return LauncherObservation::HiddenOrMinimized { pid: best.pid };
            }
            self.last_pid = None;
            LauncherObservation::NotFound
        }
    }

    /// Locate the official launcher's main window by process image name.
    pub fn find_launcher_window() -> LauncherObservation {
        LauncherProbe::default().observe()
    }

    /// Move/show/hide our own window without ever activating it.
    pub fn apply_window_placement(own_hwnd: isize, cmd: &DockCommand) {
        let hwnd = own_hwnd as HWND;
        // SAFETY: Win32 calls on our own top-level window; async variants avoid blocking on the
        // UI thread that owns it.
        unsafe {
            match *cmd {
                DockCommand::Hide => {
                    ShowWindowAsync(hwnd, SW_HIDE);
                }
                DockCommand::ShowAt { rect, topmost } => {
                    if IsWindowVisible(hwnd) == 0 {
                        ShowWindowAsync(hwnd, SW_SHOWNOACTIVATE);
                    }
                    let after = if topmost {
                        HWND_TOPMOST
                    } else {
                        HWND_NOTOPMOST
                    };
                    SetWindowPos(
                        hwnd,
                        after,
                        rect.left,
                        rect.top,
                        rect.width(),
                        rect.height(),
                        SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
                    );
                    if !topmost {
                        // Leaving topmost puts us at the top of the non-topmost band. Tuck behind
                        // a same-IL non-topmost foreground window when UIPI permits it; otherwise
                        // (elevated apps like the game, or topmost windows) drop to HWND_BOTTOM so
                        // we never remain painted over the active window.
                        let foreground = GetForegroundWindow();
                        let z_after = if !foreground.is_null()
                            && foreground != hwnd
                            && can_zorder_behind(foreground)
                        {
                            foreground
                        } else {
                            HWND_BOTTOM
                        };
                        SetWindowPos(
                            hwnd,
                            z_after,
                            0,
                            0,
                            0,
                            0,
                            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
                        );
                    }
                }
                DockCommand::CloseCompanion => {
                    if IsWindowVisible(hwnd) == 0 {
                        ShowWindowAsync(hwnd, SW_SHOWNOACTIVATE);
                    }
                }
            }
        }
    }

    /// Flags shared between the egui update loop and the docking thread.
    #[derive(Default)]
    pub struct DockShared {
        pub busy: AtomicBool,
        pub expanded: AtomicBool,
        pub launcher_attached: AtomicBool,
        pub close_requested: AtomicBool,
        pub stop: AtomicBool,
    }

    struct WinEventHookGuard(HWINEVENTHOOK);

    impl WinEventHookGuard {
        fn install(event_min: u32, event_max: u32, pid: u32) -> Option<Self> {
            // SAFETY: out-of-context hook installed and unhooked on the dock thread's message loop.
            let hook = unsafe {
                SetWinEventHook(
                    event_min,
                    event_max,
                    std::ptr::null_mut(),
                    Some(win_event_proc),
                    pid,
                    0,
                    WINEVENT_OUTOFCONTEXT,
                )
            };
            (!hook.is_null()).then_some(Self(hook))
        }
    }

    impl Drop for WinEventHookGuard {
        fn drop(&mut self) {
            // SAFETY: handle was returned by `SetWinEventHook` on this thread.
            unsafe {
                UnhookWinEvent(self.0);
            }
        }
    }

    unsafe extern "system" fn win_event_proc(
        _hook: HWINEVENTHOOK,
        _event: u32,
        _hwnd: HWND,
        _id_object: i32,
        _id_child: i32,
        _event_thread: u32,
        _event_time: u32,
    ) {
        // Waking `MsgWaitForMultipleObjects` is all the dock loop needs; it coalesces bursts and
        // reads the latest launcher rect directly.
    }

    /// Track the launcher from a background thread: egui stops calling `update` while our window
    /// is hidden, so the thread, not the frame loop, must bring it back. WinEvents wake the loop
    /// immediately on launcher drag, focus change, and minimize/restore.
    pub fn spawn_dock_thread(
        own_hwnd: isize,
        repaint: impl Fn() + Send + 'static,
    ) -> Arc<DockShared> {
        let shared = Arc::new(DockShared::default());
        let flags = Arc::clone(&shared);
        std::thread::spawn(move || {
            let started = Instant::now();
            let mut probe = LauncherProbe::default();
            let mut tracker = CompanionTracker::new(DockView::Bar);
            let _fg_hook =
                WinEventHookGuard::install(EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND, 0);
            let _min_hook =
                WinEventHookGuard::install(EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND, 0);
            let mut location_hook: Option<(u32, WinEventHookGuard)> = None;

            while !flags.stop.load(Ordering::Relaxed) {
                tracker.view = if flags.expanded.load(Ordering::Relaxed) {
                    DockView::Expanded
                } else {
                    DockView::Bar
                };
                // A DPI change lets Windows resize us; re-assert the docked size when that happens.
                if let Some((rect, _, true)) = tracker.last_applied {
                    let mut own: RECT = unsafe { std::mem::zeroed() };
                    // SAFETY: `own` is a valid out pointer for our own window.
                    if unsafe { GetWindowRect(own_hwnd as HWND, &mut own) } != 0 {
                        let own = rect_of(own);
                        if own.width() != rect.width() || own.height() != rect.height() {
                            tracker.last_applied = None;
                        }
                    }
                }
                // SAFETY: no arguments.
                let own_foreground = unsafe { GetForegroundWindow() } == own_hwnd as HWND;
                let observation = probe.observe();
                let current_pid = probe.last_pid;
                if location_hook.as_ref().map(|(pid, _)| *pid) != current_pid {
                    location_hook = current_pid.and_then(|pid| {
                        WinEventHookGuard::install(
                            EVENT_OBJECT_LOCATIONCHANGE,
                            EVENT_OBJECT_LOCATIONCHANGE,
                            pid,
                        )
                        .map(|h| (pid, h))
                    });
                }
                let cmd = tracker.decide(
                    observation,
                    flags.busy.load(Ordering::Relaxed),
                    own_foreground,
                    started.elapsed(),
                );
                let prev_attached = flags
                    .launcher_attached
                    .swap(tracker.attached, Ordering::Relaxed);
                if let Some(cmd) = cmd {
                    apply_window_placement(own_hwnd, &cmd);
                    if cmd == DockCommand::CloseCompanion {
                        flags.close_requested.store(true, Ordering::Relaxed);
                        repaint();
                        break;
                    }
                    if matches!(cmd, DockCommand::ShowAt { .. }) {
                        repaint();
                    }
                } else if prev_attached != tracker.attached {
                    repaint();
                }
                // Wait for the next WinEvent (drag, focus, minimize) or fallback timer, then drain
                // queued WinEvent messages so rapid drags coalesce into the latest launcher rect.
                // SAFETY: thread-local message queue wait and dispatch.
                unsafe {
                    MsgWaitForMultipleObjects(
                        0,
                        std::ptr::null(),
                        FALSE,
                        DOCK_POLL_MS,
                        QS_ALLINPUT,
                    );
                    let mut msg: MSG = std::mem::zeroed();
                    while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                        DispatchMessageW(&msg);
                    }
                }
            }
        });
        shared
    }

    pub fn launch_yostar_launcher(exe_path: &Path) -> Result<(), String> {
        let file = wide(exe_path);
        let verb = wide("open");
        let dir = exe_path.parent().map(wide);
        // SAFETY: all strings are NUL-terminated UTF-16 buffers that outlive the call.
        let result = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                verb.as_ptr(),
                file.as_ptr(),
                std::ptr::null(),
                dir.as_ref().map_or(std::ptr::null(), |d| d.as_ptr()),
                SW_SHOWNORMAL,
            )
        };
        if result as isize > 32 {
            Ok(())
        } else {
            Err(format!(
                "could not start {} (ShellExecute code {})",
                exe_path.display(),
                result as isize
            ))
        }
    }

    /// Holds a named mutex for the life of the process.
    pub struct InstanceGuard(HANDLE);

    impl Drop for InstanceGuard {
        fn drop(&mut self) {
            // SAFETY: the handle was created by `acquire_named_mutex` and is owned by this thread.
            unsafe {
                ReleaseMutex(self.0);
                CloseHandle(self.0);
            }
        }
    }

    /// Wait up to `INSTANCE_WAIT_MS` for exclusive ownership so a restarted process can take
    /// over from one that is still shutting down.
    fn acquire_named_mutex(name: &str) -> Option<InstanceGuard> {
        let name = wide(name);
        // SAFETY: `name` is NUL-terminated; the handle is closed on failure or by the guard.
        unsafe {
            let handle = CreateMutexW(std::ptr::null(), FALSE, name.as_ptr());
            if handle.is_null() {
                return None;
            }
            match WaitForSingleObject(handle, INSTANCE_WAIT_MS) {
                WAIT_OBJECT_0 | WAIT_ABANDONED => Some(InstanceGuard(handle)),
                _ => {
                    CloseHandle(handle);
                    None
                }
            }
        }
    }

    fn named_mutex_exists(name: &str) -> bool {
        let name = wide(name);
        // SAFETY: `name` is NUL-terminated; a returned handle is closed immediately.
        unsafe {
            let handle = OpenMutexW(SYNCHRONIZE, FALSE, name.as_ptr());
            if handle.is_null() {
                false
            } else {
                CloseHandle(handle);
                true
            }
        }
    }

    pub fn acquire_companion_instance() -> Option<InstanceGuard> {
        acquire_named_mutex(COMPANION_MUTEX_NAME)
    }

    fn signal_watcher_stop() {
        let name = wide(WATCHER_STOP_EVENT_NAME);
        // SAFETY: `name` is NUL-terminated; a returned handle is closed after signalling.
        unsafe {
            let event = OpenEventW(EVENT_MODIFY_STATE, FALSE, name.as_ptr());
            if !event.is_null() {
                SetEvent(event);
                CloseHandle(event);
            }
        }
    }

    fn spawn_watcher(gui_exe: &Path) -> Result<(), String> {
        std::process::Command::new(gui_exe)
            .arg("--watch")
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map(drop)
            .map_err(|e| format!("cannot start watcher {}: {e}", gui_exe.display()))
    }

    pub fn is_startup_watcher_enabled() -> bool {
        use winreg::enums::HKEY_CURRENT_USER;
        winreg::RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey(RUN_SUBKEY)
            .and_then(|run| run.get_value::<String, _>(RUN_VALUE_NAME))
            .is_ok()
    }

    pub fn set_startup_watcher_enabled(enabled: bool, gui_exe: &Path) -> Result<(), String> {
        use winreg::enums::HKEY_CURRENT_USER;
        let (run, _) = winreg::RegKey::predef(HKEY_CURRENT_USER)
            .create_subkey(RUN_SUBKEY)
            .map_err(|e| format!("cannot open {RUN_SUBKEY}: {e}"))?;
        if enabled {
            run.set_value(
                RUN_VALUE_NAME,
                &format!("\"{}\" --watch", gui_exe.display()),
            )
            .map_err(|e| format!("cannot write startup entry: {e}"))?;
            // Stop any existing or wind-down watcher and let the fresh process take ownership via
            // the watcher mutex so rapid off->on toggles cannot leave no watcher running.
            signal_watcher_stop();
            spawn_watcher(gui_exe)?;
        } else {
            match run.delete_value(RUN_VALUE_NAME) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("cannot remove startup entry: {e}")),
            }
            signal_watcher_stop();
        }
        Ok(())
    }

    /// Stop the running watcher and start one from `gui_exe` (after a self-update swapped it).
    pub fn restart_background_watcher(gui_exe: &Path) -> Result<(), String> {
        signal_watcher_stop();
        spawn_watcher(gui_exe)
    }

    /// `--watch` entry point: wait for the launcher and attach a companion once per launcher run.
    pub fn run_background_watcher() {
        let Some(_instance) = acquire_named_mutex(WATCHER_MUTEX_NAME) else {
            return;
        };
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        let event_name = wide(WATCHER_STOP_EVENT_NAME);
        // SAFETY: `event_name` is NUL-terminated; the handle is closed before returning.
        let stop = unsafe { CreateEventW(std::ptr::null(), TRUE, FALSE, event_name.as_ptr()) };
        if stop.is_null() {
            return;
        }
        // A stop signal aimed at the previous holder must not stop this one. Recheck the Run key
        // right after resetting so a disable that raced ahead of event creation still stops us.
        // SAFETY: valid event handle.
        unsafe { ResetEvent(stop) };
        if !is_startup_watcher_enabled() {
            // SAFETY: closing the handle created above.
            unsafe { CloseHandle(stop) };
            return;
        }

        let mut probe = LauncherProbe::default();
        let mut last_attached_pid: Option<u32> = None;
        // SAFETY: valid event handle for every wait.
        while unsafe { WaitForSingleObject(stop, WATCHER_POLL_MS) } != WAIT_OBJECT_0 {
            match probe.observe() {
                LauncherObservation::NotFound => {
                    if last_attached_pid.is_some_and(|pid| !process_alive(pid)) {
                        last_attached_pid = None;
                    }
                }
                LauncherObservation::HiddenOrMinimized { .. } => {}
                LauncherObservation::Visible { pid, .. } => {
                    if last_attached_pid == Some(pid) {
                        continue;
                    }
                    last_attached_pid = Some(pid);
                    if named_mutex_exists(COMPANION_MUTEX_NAME) {
                        continue;
                    }
                    let Ok(child) = std::process::Command::new(&exe)
                        .args(["--attach", "--no-launch"])
                        .spawn()
                    else {
                        continue;
                    };
                    let handles = [child.as_raw_handle() as HANDLE, stop];
                    // SAFETY: both handles stay valid while `child` and `stop` are alive.
                    let woke = unsafe {
                        WaitForMultipleObjects(
                            handles.len() as u32,
                            handles.as_ptr(),
                            FALSE,
                            INFINITE,
                        )
                    };
                    if woke == WAIT_OBJECT_0 + 1 {
                        break;
                    }
                }
            }
        }
        // SAFETY: closing the handle created above.
        unsafe { CloseHandle(stop) };
    }
}

#[cfg(not(windows))]
mod stub {
    use super::*;
    use std::path::Path;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    const UNSUPPORTED: &str = "the launcher companion is only available on Windows";

    #[derive(Default)]
    pub struct DockShared {
        pub busy: AtomicBool,
        pub expanded: AtomicBool,
        pub launcher_attached: AtomicBool,
        pub close_requested: AtomicBool,
        pub stop: AtomicBool,
    }

    pub struct InstanceGuard;

    pub fn find_launcher_window() -> LauncherObservation {
        LauncherObservation::NotFound
    }

    pub fn apply_window_placement(_own_hwnd: isize, _cmd: &DockCommand) {}

    pub fn spawn_dock_thread(
        _own_hwnd: isize,
        _repaint: impl Fn() + Send + 'static,
    ) -> Arc<DockShared> {
        Arc::new(DockShared::default())
    }

    pub fn launch_yostar_launcher(_exe_path: &Path) -> Result<(), String> {
        Err(UNSUPPORTED.into())
    }

    pub fn acquire_companion_instance() -> Option<InstanceGuard> {
        Some(InstanceGuard)
    }

    pub fn is_startup_watcher_enabled() -> bool {
        false
    }

    pub fn set_startup_watcher_enabled(_enabled: bool, _gui_exe: &Path) -> Result<(), String> {
        Err(UNSUPPORTED.into())
    }

    pub fn restart_background_watcher(_gui_exe: &Path) -> Result<(), String> {
        Err(UNSUPPORTED.into())
    }

    pub fn run_background_watcher() {
        eprintln!("{UNSUPPORTED}");
    }
}

#[cfg(not(windows))]
pub use stub::*;
#[cfg(windows)]
pub use win::DockShared;

#[cfg(test)]
mod tests {
    use super::*;

    const LAUNCHER_DIP: (i32, i32) = (1300, 754);

    fn launcher_at(x: i32, y: i32, scale: f32) -> RectI {
        let w = (LAUNCHER_DIP.0 as f32 * scale).round() as i32;
        let h = (LAUNCHER_DIP.1 as f32 * scale).round() as i32;
        RectI::from_xywh(x, y, w, h)
    }

    fn centered_launcher(work: RectI, scale: f32) -> RectI {
        let r = launcher_at(0, 0, scale);
        RectI::from_xywh(
            work.left + (work.width() - r.width()) / 2,
            work.top + (work.height() - r.height()) / 2,
            r.width(),
            r.height(),
        )
    }

    fn inside(r: RectI, work: RectI) -> bool {
        r.left >= work.left && r.top >= work.top && r.right <= work.right && r.bottom <= work.bottom
    }

    fn visible(rect: RectI, work_area: RectI, scale: f32, fg: bool) -> LauncherObservation {
        LauncherObservation::Visible {
            pid: 7,
            rect,
            work_area,
            dpi_scale: scale,
            launcher_is_foreground: fg,
            game_is_foreground: false,
        }
    }

    #[test]
    fn bar_docks_above_launcher_at_100_percent() {
        let work = RectI::new(0, 0, 1920, 1040);
        let launcher = centered_launcher(work, 1.0);
        assert_eq!(launcher, RectI::new(310, 143, 1610, 897));
        let bar = compute_dock_rect(DockView::Bar, launcher, work, 1.0);
        // Visible card is 320..1600 x 153..887; the bar sits 4px above it at full card width.
        assert_eq!(bar, RectI::new(320, 105, 1600, 149));
    }

    #[test]
    fn bar_stays_on_screen_at_125_percent_on_1080p() {
        // 1920x1080 @125% is a 1536x864 DIP desktop; the scaled launcher fills almost all of it.
        let work = RectI::new(0, 0, 1920, 1020);
        let launcher = centered_launcher(work, 1.25);
        let bar = compute_dock_rect(DockView::Bar, launcher, work, 1.25);
        assert_eq!(bar.height(), 55);
        // 1625px window minus the 13px (10 DIP) shadow inset on each side.
        assert_eq!(bar.width(), 1599);
        assert!(inside(bar, work), "{bar:?}");
        // No room above or below, so the bar pins to the top of the work area.
        assert_eq!(bar.top, 0);
        assert_eq!(
            bar.left + bar.width() / 2,
            launcher.left + launcher.width() / 2
        );
    }

    #[test]
    fn bar_flips_below_when_launcher_is_dragged_to_top_edge() {
        let work = RectI::new(0, 0, 1920, 1040);
        let launcher = launcher_at(200, 0, 1.0);
        let bar = compute_dock_rect(DockView::Bar, launcher, work, 1.0);
        assert_eq!(bar.top, 744 + 4);
        assert_eq!(bar.height(), 44);
        assert!(inside(bar, work));
    }

    #[test]
    fn bar_pins_inside_tiny_screen_and_clamps_horizontally() {
        let work = RectI::new(0, 0, 1280, 720);
        let launcher = launcher_at(-10, -10, 1.0);
        let bar = compute_dock_rect(DockView::Bar, launcher, work, 1.0);
        assert_eq!(bar.top, 0);
        assert_eq!(bar.width(), 1264);
        assert!(inside(bar, work), "{bar:?}");

        // Launcher dragged mostly off the left edge of a secondary monitor.
        let work = RectI::new(-1920, 0, 0, 1040);
        let bar = compute_dock_rect(DockView::Bar, launcher_at(-2900, 300, 1.0), work, 1.0);
        assert_eq!(bar.left, -1920);
        assert!(inside(bar, work), "{bar:?}");

        // Small updater card still gets the minimum bar width.
        let work = RectI::new(0, 0, 1920, 1040);
        let updater = RectI::from_xywh(600, 300, 730, 550);
        let bar = compute_dock_rect(DockView::Bar, updater, work, 1.0);
        assert_eq!(bar.width(), 710);
        let tiny_card = RectI::from_xywh(600, 300, 420, 320);
        assert_eq!(
            compute_dock_rect(DockView::Bar, tiny_card, work, 1.0).width(),
            520
        );
    }

    #[test]
    fn expanded_view_is_clamped_inside_work_area() {
        let work = RectI::new(0, 0, 1920, 1040);
        let launcher = centered_launcher(work, 1.0);
        let expanded = compute_dock_rect(DockView::Expanded, launcher, work, 1.0);
        assert_eq!((expanded.width(), expanded.height()), (880, 660));
        assert_eq!(expanded.top, 105);
        assert_eq!(expanded.left, 960 - 440);

        let small = RectI::new(0, 0, 1024, 600);
        let expanded = compute_dock_rect(DockView::Expanded, launcher_at(0, 200, 1.0), small, 1.0);
        assert_eq!((expanded.width(), expanded.height()), (880, 584));
        assert!(inside(expanded, small), "{expanded:?}");

        let work = RectI::new(0, 0, 1920, 1020);
        let expanded = compute_dock_rect(
            DockView::Expanded,
            centered_launcher(work, 1.25),
            work,
            1.25,
        );
        assert_eq!((expanded.width(), expanded.height()), (1100, 825));
        assert!(inside(expanded, work), "{expanded:?}");
    }

    #[test]
    fn tracker_follows_launcher_and_skips_redundant_moves() {
        let work = RectI::new(0, 0, 1920, 1040);
        let launcher = centered_launcher(work, 1.0);
        let mut t = CompanionTracker::new(DockView::Bar);
        let zero = Duration::ZERO;

        let first = t.decide(visible(launcher, work, 1.0, true), false, false, zero);
        let bar = compute_dock_rect(DockView::Bar, launcher, work, 1.0);
        assert_eq!(
            first,
            Some(DockCommand::ShowAt {
                rect: bar,
                topmost: true
            })
        );
        assert!(t.attached && t.seen_launcher);
        assert_eq!(
            t.decide(visible(launcher, work, 1.0, true), false, false, zero),
            None
        );

        // Neither window focused: drop topmost so other apps can cover us.
        assert_eq!(
            t.decide(visible(launcher, work, 1.0, false), false, false, zero),
            Some(DockCommand::ShowAt {
                rect: bar,
                topmost: false
            })
        );
        // Our own window focused keeps us above the launcher.
        assert_eq!(
            t.decide(visible(launcher, work, 1.0, false), false, true, zero),
            Some(DockCommand::ShowAt {
                rect: bar,
                topmost: true
            })
        );

        t.view = DockView::Expanded;
        let expanded = compute_dock_rect(DockView::Expanded, launcher, work, 1.0);
        assert_eq!(
            t.decide(visible(launcher, work, 1.0, false), false, true, zero),
            Some(DockCommand::ShowAt {
                rect: expanded,
                topmost: true
            })
        );
    }

    #[test]
    fn tracker_hides_with_launcher_unless_busy() {
        let work = RectI::new(0, 0, 1920, 1040);
        let launcher = centered_launcher(work, 1.0);
        let zero = Duration::ZERO;
        let hidden = LauncherObservation::HiddenOrMinimized { pid: 7 };

        let mut t = CompanionTracker::new(DockView::Bar);
        t.decide(visible(launcher, work, 1.0, true), false, false, zero);
        assert_eq!(
            t.decide(hidden, false, false, zero),
            Some(DockCommand::Hide)
        );
        assert!(!t.attached);
        assert_eq!(t.decide(hidden, false, false, zero), None);
        // Restored launcher shows us again.
        assert!(matches!(
            t.decide(visible(launcher, work, 1.0, true), false, false, zero),
            Some(DockCommand::ShowAt { .. })
        ));

        // Launcher minimizes on game start while a patch runs: stay visible with progress.
        let mut busy = CompanionTracker::new(DockView::Bar);
        busy.decide(visible(launcher, work, 1.0, true), true, false, zero);
        assert_eq!(busy.decide(hidden, true, false, zero), None);
        assert!(matches!(busy.last_applied, Some((_, _, true))));
        // Once the task ends the companion follows the hidden launcher.
        assert_eq!(
            busy.decide(hidden, false, false, zero),
            Some(DockCommand::Hide)
        );

        // Clicking from the launcher directly into the running game hides the bar while idle,
        // and brings it back as soon as the launcher regains focus.
        let game_fg = LauncherObservation::Visible {
            pid: 7,
            rect: launcher,
            work_area: work,
            dpi_scale: 1.0,
            launcher_is_foreground: false,
            game_is_foreground: true,
        };
        let mut t = CompanionTracker::new(DockView::Bar);
        t.decide(visible(launcher, work, 1.0, true), false, false, zero);
        assert_eq!(
            t.decide(game_fg, false, false, zero),
            Some(DockCommand::Hide)
        );
        assert!(!t.attached);
        assert_eq!(t.decide(game_fg, false, false, zero), None);
        assert!(matches!(
            t.decide(visible(launcher, work, 1.0, true), false, false, zero),
            Some(DockCommand::ShowAt { topmost: true, .. })
        ));
    }

    #[test]
    fn tracker_closes_after_launcher_exits_but_waits_during_startup_grace() {
        let work = RectI::new(0, 0, 1920, 1040);
        let launcher = centered_launcher(work, 1.0);
        let early = Duration::from_secs(5);
        let late = STARTUP_GRACE + Duration::from_secs(1);

        let mut t = CompanionTracker::new(DockView::Bar);
        assert_eq!(
            t.decide(LauncherObservation::NotFound, false, false, early),
            None
        );
        assert!(!t.grace_deadline_passed);
        t.decide(visible(launcher, work, 1.0, true), false, false, early);
        assert_eq!(
            t.decide(LauncherObservation::NotFound, true, false, early),
            Some(DockCommand::CloseCompanion),
            "a seen launcher exiting closes even while busy; the close path waits for the task"
        );

        // Launcher never appeared: give up after the grace period unless the user is working.
        let mut never = CompanionTracker::new(DockView::Bar);
        assert_eq!(
            never.decide(LauncherObservation::NotFound, false, false, late),
            Some(DockCommand::CloseCompanion)
        );
        let mut busy = CompanionTracker::new(DockView::Bar);
        assert_eq!(
            busy.decide(LauncherObservation::NotFound, true, false, late),
            None
        );
        let mut expanded = CompanionTracker::new(DockView::Expanded);
        assert_eq!(
            expanded.decide(LauncherObservation::NotFound, false, false, late),
            None
        );
    }
}

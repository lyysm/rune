//! Win32 OS window move/resize drag initiation, `WM_NCLBUTTONDOWN` handoff, and manual
//! `SetWindowPos` dragging for already-consumed `WM_POINTER*` contacts.

use std::ptr;
use std::sync::{Arc, Mutex};

use rune_win32::Win32::Foundation::{HWND, POINT, POINTS, RECT};
use rune_win32::Win32::UI::Input::KeyboardAndMouse::{GetCapture, ReleaseCapture};
use rune_win32::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetSystemMetrics, GetWindowRect, IsWindowVisible, IsZoomed, PostMessageW,
    SIZE_MAXIMIZED, SIZE_MINIMIZED, SM_CXDRAG, SM_CYDRAG, SW_RESTORE, SWP_NOACTIVATE,
    SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos, ShowWindow, WM_NCLBUTTONDOWN,
};

use crate::event::{MouseButton, TouchPhase};

use super::SendHwnd;
use super::event_loop::EventLoopThreadExecutor;
use super::pointer::{pressed_button_bit, should_release_capture};
use super::state::{PendingOsDrag, WindowFlags, WindowState};
use super::window::pack_points;
use super::wndproc::WindowData;

/// Active pointer-driven window move for a `WM_POINTER*` contact whose `WM_POINTERDOWN` was
/// already consumed by Rune (for example, a `TOUCH_SLOP`-deferred touch drag on
/// `El::window_drag_thresholded()` or `Tx::drag_window()` called inside `WM_POINTERUPDATE`).
///
/// Once `WM_POINTERDOWN` is consumed instead of passed to `DefWindowProcW`, Windows never promotes
/// that contact to `VK_LBUTTON` (and selectively forwarding later `WM_POINTERUPDATE` messages is
/// undefined behavior), so `PostMessageW(WM_NCLBUTTONDOWN, HTCAPTION)` exits immediately. Moving
/// the window via `SetWindowPos` from the contact's physical screen coordinates uses Win32's
/// implicit pointer capture until lift or cancellation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ActiveTouchDrag {
    pub(crate) pointer_id: u32,
    /// Last physical screen-pixel coordinate applied (or the anchor when the drag started).
    pub(crate) last_screen: (i32, i32),
}

/// Per-window state for in-contact pointer-move window drags.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TouchDragState {
    /// Scoped `(pointer_id, screen_pos)` while synchronously dispatching an in-contact
    /// `TouchPhase::Moved` sample (dropped before draining buffered events).
    pub(crate) active_move: Option<(u32, (i32, i32))>,
    /// Currently running manual pointer-driven window drag, if any.
    pub(crate) active: Option<ActiveTouchDrag>,
}

impl TouchDragState {
    /// Returns whether `pointer_id` currently owns an active manual touch window drag.
    #[inline]
    pub(crate) fn owns(&self, pointer_id: u32) -> bool {
        self.active.is_some_and(|d| d.pointer_id == pointer_id)
    }

    /// Clears the active manual touch window drag if it belongs to `pointer_id`.
    #[inline]
    pub(crate) fn cancel_pointer(&mut self, pointer_id: u32) {
        if self.owns(pointer_id) {
            self.active = None;
        }
    }
}

/// Outcome of claiming an OS drag request in [`plan_os_drag`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OsDragAction {
    /// Deferred, rejected, or already owned by an active drag.
    None,
    /// Release mouse capture and post `WM_NCLBUTTONDOWN` to enter Win32's modal move/size loop.
    PostNcDown,
    /// Begin a manual `SetWindowPos` drag driven by an already-consumed in-contact pointer.
    StartTouchDrag { pointer_id: u32, screen: (i32, i32) },
}

/// Result of feeding one `WM_POINTER*` sample into [`step_touch_drag_sample`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TouchDragSample {
    /// Sample does not belong to an active manual touch drag.
    Pass,
    /// Active touch drag consumed a `Moved` sample; apply `(dx, dy)` in physical screen pixels.
    Moved(i32, i32),
    /// Active touch drag ended (`Ended` or `Cancelled`); flush any queued delta and deliver the
    /// terminal phase normally so callers stay balanced.
    Ended,
}

/// Temporarily records the active `WM_POINTERDOWN` or in-contact `WM_POINTERUPDATE` contact while
/// dispatching `send_touch_event_scoped` without holding the `WindowState` mutex across the
/// callback. Dropped before buffered events drain so re-entrant events cannot inherit it.
pub(crate) enum ActivePointerGuard<'a> {
    Down { userdata: &'a WindowData, prev: Option<(u32, (i32, i32))> },
    Move { userdata: &'a WindowData, prev: Option<(u32, (i32, i32))> },
}

impl<'a> ActivePointerGuard<'a> {
    pub(crate) fn enter_down(userdata: &'a WindowData, pointer_id: u32, origin: (i32, i32)) -> Self {
        let prev = userdata.window_state_lock().active_pointer_down.replace((pointer_id, origin));
        Self::Down { userdata, prev }
    }

    pub(crate) fn enter_move(userdata: &'a WindowData, pointer_id: u32, screen: (i32, i32)) -> Self {
        let prev =
            userdata.window_state_lock().touch_drag.active_move.replace((pointer_id, screen));
        Self::Move { userdata, prev }
    }
}

impl Drop for ActivePointerGuard<'_> {
    fn drop(&mut self) {
        match *self {
            Self::Down { userdata, prev } => {
                userdata.window_state_lock().active_pointer_down = prev;
            }
            Self::Move { userdata, prev } => {
                userdata.window_state_lock().touch_drag.active_move = prev;
            }
        }
    }
}

impl WindowState {
    /// Cancels any deferred mouse/pen caption drag and any active manual touch window drag.
    #[inline]
    pub(crate) fn cancel_client_drags(&mut self) {
        self.pending_drag = None;
        self.touch_drag.active = None;
    }

    /// Cancels client-side drags on `WM_SIZE`, keeping an active manual touch drag alive across
    /// `SIZE_RESTORED` (such as `SW_RESTORE` at drag start or cross-monitor `WM_DPICHANGED`
    /// resizes) while cancelling on minimize or maximize.
    #[inline]
    pub(crate) fn cancel_client_drags_on_size(&mut self, size_kind: u32) {
        if !self.window_flags().contains(WindowFlags::MARKER_IN_SIZE_MOVE) {
            self.pending_drag = None;
        }
        if matches!(size_kind, SIZE_MAXIMIZED | SIZE_MINIMIZED) {
            self.touch_drag.active = None;
        }
    }

    /// Clears all pointer and OS-drag tracking when the window is destroyed.
    #[inline]
    pub(crate) fn reset_pointer_drags(&mut self) {
        self.pending_drag = None;
        self.active_pointer_down = None;
        self.promoted_drag_pointer = None;
        self.touch_drag = TouchDragState::default();
        self.active_rune_pointers.clear();
        self.forwarded_drag_pointers.clear();
    }
}

/// Schedules or immediately runs an OS move/size drag request on the window's UI thread.
pub(crate) fn start_os_drag(
    window: SendHwnd,
    state: &Arc<Mutex<WindowState>>,
    thread_executor: &EventLoopThreadExecutor,
    wparam: usize,
    defer_caption: bool,
) {
    let state = Arc::clone(state);
    thread_executor.execute_in_thread(move || {
        let hwnd = window.raw();
        let threshold = if defer_caption { system_drag_threshold() } else { (0, 0) };
        let action = {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let left_held =
                (guard.mouse.pressed_buttons & pressed_button_bit(MouseButton::Left)) != 0;
            plan_os_drag(&mut guard, defer_caption, left_held, threshold)
        };
        match action {
            OsDragAction::None => {}
            OsDragAction::PostNcDown => {
                // SAFETY: lock is released; `hwnd` belongs to this UI thread.
                unsafe { dispatch_os_drag_unlocked(hwnd, wparam) };
            }
            OsDragAction::StartTouchDrag { pointer_id, screen } => {
                // SAFETY: lock is released; `hwnd` belongs to this UI thread.
                unsafe { begin_touch_drag_unlocked(hwnd, &state, pointer_id, screen) };
            }
        }
    });
}

/// Claims an OS drag request from `drag_window` (`defer_caption = true`) or `drag_resize_window`
/// (`defer_caption = false`).
///
/// - Inside a synchronous `WM_POINTERDOWN` dispatch (`active_pointer_down`), tags
///   `promoted_drag_pointer` so `WM_POINTERDOWN` and its follow-up pointer messages forward to
///   `DefWindowProcW` for native pointer-to-mouse promotion, and defers caption drags behind
///   `threshold` from the pointer's press origin.
/// - Inside a synchronous in-contact `WM_POINTERUPDATE` dispatch (`touch_drag.active_move`) for a
///   caption drag with no held left mouse button, starts a manual `SetWindowPos` drag anchored at
///   the contact's physical screen position because `WM_POINTERDOWN` was already consumed.
pub(crate) fn plan_os_drag(
    state: &mut WindowState,
    defer_caption: bool,
    left_held: bool,
    threshold: (u32, u32),
) -> OsDragAction {
    if state.is_fullscreen() {
        state.cancel_client_drags();
        return OsDragAction::None;
    }
    if let Some((pointer_id, origin)) = state.active_pointer_down {
        if state.dragging
            || state.pending_drag.is_some()
            || state.promoted_drag_pointer.is_some()
            || state.touch_drag.active.is_some()
        {
            return OsDragAction::None;
        }
        state.promoted_drag_pointer = Some(pointer_id);
        if defer_caption {
            let pending = PendingOsDrag { origin, threshold };
            if !pending.exceeded_by(origin) {
                state.pending_drag = Some(pending);
                return OsDragAction::None;
            }
        }
        return if state.begin_os_drag_tracking() {
            OsDragAction::PostNcDown
        } else {
            OsDragAction::None
        };
    }
    if state.dragging
        || state.promoted_drag_pointer.is_some()
        || state.touch_drag.active.is_some()
    {
        return OsDragAction::None;
    }
    if defer_caption
        && !left_held
        && let Some((pointer_id, screen)) = state.touch_drag.active_move
    {
        if state.pending_drag.is_some() {
            return OsDragAction::None;
        }
        state.touch_drag.active = Some(ActiveTouchDrag { pointer_id, last_screen: screen });
        return OsDragAction::StartTouchDrag { pointer_id, screen };
    }
    let start = if defer_caption {
        state.begin_or_defer_caption_drag(left_held, threshold)
    } else {
        state.begin_os_drag_tracking()
    };
    if start { OsDragAction::PostNcDown } else { OsDragAction::None }
}

/// Test helper returning whether [`plan_os_drag`] immediately posts `WM_NCLBUTTONDOWN`.
#[cfg(test)]
pub(crate) fn begin_os_drag(
    state: &mut WindowState,
    defer_caption: bool,
    left_held: bool,
    threshold: (u32, u32),
) -> bool {
    matches!(plan_os_drag(state, defer_caption, left_held, threshold), OsDragAction::PostNcDown)
}

/// Advances or terminates an active manual touch window drag for one `WM_POINTER*` sample.
pub(crate) fn step_touch_drag_sample(
    state: &mut WindowState,
    pointer_id: u32,
    phase: TouchPhase,
    screen: (i32, i32),
) -> TouchDragSample {
    let Some(mut drag) = state.touch_drag.active else {
        return TouchDragSample::Pass;
    };
    if drag.pointer_id != pointer_id {
        return TouchDragSample::Pass;
    }
    if state.is_fullscreen() {
        state.touch_drag.active = None;
        return TouchDragSample::Pass;
    }
    match phase {
        TouchPhase::Moved => {
            let dx = screen.0.saturating_sub(drag.last_screen.0);
            let dy = screen.1.saturating_sub(drag.last_screen.1);
            drag.last_screen = screen;
            state.touch_drag.active = Some(drag);
            TouchDragSample::Moved(dx, dy)
        }
        TouchPhase::Ended | TouchPhase::Cancelled => {
            state.touch_drag.active = None;
            TouchDragSample::Ended
        }
        TouchPhase::Started => {
            // Reused `pointerId` for a fresh contact: drop the stale drag.
            state.touch_drag.active = None;
            TouchDragSample::Pass
        }
    }
}

/// Computes the top-left screen coordinate for a window restored from `max_rect` to
/// `restored_width` so `pointer_screen` stays at the same proportional horizontal position and
/// top offset within the titlebar.
pub(crate) fn restored_drag_origin(
    max_rect: RECT,
    restored_width: i32,
    pointer_screen: (i32, i32),
) -> (i32, i32) {
    let max_w = max_rect.right.saturating_sub(max_rect.left).max(1);
    let norm_w = restored_width.max(1);
    let rel_x = (f64::from(pointer_screen.0.saturating_sub(max_rect.left)) / f64::from(max_w))
        .clamp(0.0, 1.0);
    let offset_x = ((rel_x * f64::from(norm_w)).round() as i32).clamp(0, norm_w);
    let offset_y = pointer_screen.1.saturating_sub(max_rect.top).max(0);
    (pointer_screen.0.saturating_sub(offset_x), pointer_screen.1.saturating_sub(offset_y))
}

/// Restores a visible maximized window under `screen` when a manual touch window drag begins so
/// subsequent `SetWindowPos` deltas move a normal-state window instead of a maximized frame.
/// Callers must not hold `WindowState`'s mutex.
unsafe fn begin_touch_drag_unlocked(
    hwnd: HWND,
    state: &Arc<Mutex<WindowState>>,
    pointer_id: u32,
    screen: (i32, i32),
) {
    if hwnd.is_null() {
        return;
    }
    // SAFETY: `hwnd` is a live window owned by this UI thread.
    if unsafe { IsZoomed(hwnd) == 0 || IsWindowVisible(hwnd) == 0 } {
        return;
    }
    let mut max_rect = RECT::default();
    // SAFETY: queries the maximized outer bounds before restoring.
    if unsafe { GetWindowRect(hwnd, &mut max_rect) } == 0 {
        return;
    }
    // SAFETY: lock is released; restores `hwnd` to its normal size on this UI thread.
    crate::win32::ignore(unsafe { ShowWindow(hwnd, SW_RESTORE) });
    let still_active = {
        let guard = state.lock().unwrap_or_else(|e| e.into_inner());
        !guard.is_fullscreen() && guard.touch_drag.owns(pointer_id)
    };
    if !still_active {
        return;
    }
    let mut restored = RECT::default();
    // SAFETY: queries the actual restored outer bounds after `SW_RESTORE`.
    if unsafe { GetWindowRect(hwnd, &mut restored) } == 0 {
        return;
    }
    let (x, y) = restored_drag_origin(max_rect, restored.right - restored.left, screen);
    // SAFETY: lock is released; repositions the restored window under the dragging contact.
    crate::win32::ignore(unsafe {
        SetWindowPos(
            hwnd,
            ptr::null_mut(),
            x,
            y,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_NOACTIVATE,
        )
    });
}

/// Moves `hwnd` by `delta` physical screen pixels without resizing, changing Z-order, or
/// activating it. Callers must not hold `WindowState`'s mutex because `SetWindowPos` delivers
/// `WM_WINDOWPOSCHANGED` / `WM_MOVE` (and possibly `WM_DPICHANGED`) synchronously.
pub(crate) unsafe fn move_window_by_unlocked(hwnd: HWND, delta: (i32, i32)) {
    if hwnd.is_null() || delta == (0, 0) {
        return;
    }
    let mut rect = RECT::default();
    // SAFETY: `hwnd` is a live window owned by this UI thread; `rect` is writable.
    if unsafe { GetWindowRect(hwnd, &mut rect) } == 0 {
        return;
    }
    let x = rect.left.saturating_add(delta.0);
    let y = rect.top.saturating_add(delta.1);
    // SAFETY: lock is released; `hwnd` belongs to this UI thread and only its origin changes.
    crate::win32::ignore(unsafe {
        SetWindowPos(
            hwnd,
            ptr::null_mut(),
            x,
            y,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_NOACTIVATE,
        )
    });
}

/// Normalizes raw `SM_CXDRAG` / `SM_CYDRAG` metrics into non-negative physical-pixel thresholds.
#[inline]
pub(crate) const fn normalize_drag_threshold(cx: i32, cy: i32) -> (u32, u32) {
    (cx.unsigned_abs(), cy.unsigned_abs())
}

/// Queries Win32's `(SM_CXDRAG, SM_CYDRAG)` pointer-drag deadband in physical pixels.
#[inline]
pub(crate) fn system_drag_threshold() -> (u32, u32) {
    // SAFETY: `GetSystemMetrics` is a pure query for documented `SM_C*DRAG` indices.
    unsafe { normalize_drag_threshold(GetSystemMetrics(SM_CXDRAG), GetSystemMetrics(SM_CYDRAG)) }
}

/// Releases window capture (if still owned) and posts `WM_NCLBUTTONDOWN` to enter an OS move/size
/// loop. Callers must call `WindowState::begin_os_drag_tracking` and drop the `WindowState` lock
/// first so synchronous `WM_CAPTURECHANGED` neither deadlocks nor emits `CaptureLost`.
pub(crate) unsafe fn dispatch_os_drag_unlocked(hwnd: HWND, wparam: usize) {
    let mut pos = POINT::default();
    // SAFETY: packs screen `(x, y)` BY VALUE into `LPARAM` (never a dangling `&POINTS`).
    unsafe {
        crate::win32::ignore(GetCursorPos(&mut pos));
        if should_release_capture(true, hwnd, GetCapture()) {
            crate::win32::ignore(ReleaseCapture());
        }
        let packed = pack_points(POINTS {
            x: pos.x as i16,
            y: pos.y as i16,
        });
        crate::win32::ignore(PostMessageW(hwnd, WM_NCLBUTTONDOWN, wparam, packed));
    }
}

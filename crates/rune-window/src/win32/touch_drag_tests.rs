//! Regression tests for Win32 manual `SetWindowPos` window dragging triggered by already-consumed
//! in-contact `WM_POINTERUPDATE` contacts (such as `TOUCH_SLOP`-deferred touch drags on
//! `El::window_drag_thresholded()`).

use std::cell::{Cell, RefCell};

use rune_win32::Win32::Foundation::{HWND, POINT, POINTS, RECT};
use rune_win32::Win32::UI::Input::Pointer::{
    POINTER_FLAG_CANCELED, POINTER_FLAG_DOWN, POINTER_FLAG_INCONTACT, POINTER_FLAG_UP,
    POINTER_FLAG_UPDATE, POINTER_INFO,
};
use rune_win32::Win32::UI::WindowsAndMessaging::{
    GetWindowRect, MSG, PM_REMOVE, PT_TOUCH, PeekMessageW, SIZE_MAXIMIZED, SIZE_MINIMIZED,
    SIZE_RESTORED, SendMessageW, WM_CANCELMODE, WM_CAPTURECHANGED, WM_ENTERSIZEMOVE,
    WM_EXITSIZEMOVE, WM_KILLFOCUS, WM_NCACTIVATE, WM_NCLBUTTONDOWN, WM_POINTERCAPTURECHANGED,
    WM_POINTERDOWN, WM_POINTERUP, WM_POINTERUPDATE, WM_SIZE,
};

use crate::backend::WindowBackend;
use crate::dpi::{LogicalSize, PhysicalPosition};
use crate::event::{MouseButton, TouchPhase, WindowEvent};
use crate::platform::windows::Win32PointerSample;
use crate::win32::event_loop::InternalEvent;
use crate::win32::hooks::{ButtonDownKind, with_live_window};
use crate::win32::hwnd_to_window_id;
use crate::win32::os_drag::{
    ActiveTouchDrag, OsDragAction, TouchDragSample, move_window_by_unlocked, plan_os_drag,
    restored_drag_origin, step_touch_drag_sample,
};
use crate::win32::state::{PendingOsDrag, WindowState};
use crate::win32::window::pack_points;
use crate::win32::wndproc::ProcResult;
use crate::win32::wndproc_tests::{HandlerGuard, WndProcTestLoop};
use crate::window::{Fullscreen, Theme, WindowAttributes};

use super::{
    MI_WP_SIGNATURE, PointerFrame, dispatch_pointer_sample_batch_with_drag,
    emit_button_down_with_extra, handle_pointer_message, should_forward_pointer_to_def_proc,
};

fn take_nc_down(hwnd: HWND) -> Option<usize> {
    let mut msg = MSG::default();
    // SAFETY: removes any queued `WM_NCLBUTTONDOWN` so tests never enter a modal move/size loop.
    (unsafe { PeekMessageW(&mut msg, hwnd, WM_NCLBUTTONDOWN, WM_NCLBUTTONDOWN, PM_REMOVE) } != 0)
        .then_some(msg.wParam)
}

fn window_origin(hwnd: HWND) -> (i32, i32) {
    let mut rect = RECT::default();
    // SAFETY: `hwnd` is a live test window on this thread.
    assert_ne!(unsafe { GetWindowRect(hwnd, &mut rect) }, 0);
    (rect.left, rect.top)
}

fn touch_info(id: u32, flags: u32, screen: (i32, i32)) -> POINTER_INFO {
    POINTER_INFO {
        pointerType: PT_TOUCH,
        pointerId: id,
        pointerFlags: flags,
        ptPixelLocation: POINT { x: screen.0, y: screen.1 },
        ..Default::default()
    }
}

fn dispatch_touch_frame(
    hwnd: HWND,
    infos: &[POINTER_INFO],
    pointer_id: u32,
    is_pointer_down: bool,
    skipped: &Cell<u32>,
    moves: &RefCell<Vec<(i32, i32)>>,
) -> bool {
    let window_id = hwnd_to_window_id(hwnd);
    with_live_window(hwnd as isize, |wd| {
        dispatch_pointer_sample_batch_with_drag(
            window_id,
            PointerFrame { infos, pointers_per_frame: 1, pointer_id, is_pointer_down },
            wd,
            |_, _| {
                Some((
                    PhysicalPosition::new(50.0, 20.0),
                    None,
                    Some(Win32PointerSample::Touch(None)),
                ))
            },
            |id| skipped.set(id),
            |delta| {
                moves.borrow_mut().push(delta);
                // SAFETY: `WindowState` lock is not held; `hwnd` is a live test window.
                unsafe { move_window_by_unlocked(hwnd, delta) };
            },
        )
    })
    .expect("live window")
}

#[test]
fn pointer_update_drag_moves_live_hwnd_and_coalesces_samples() {
    let mut lp = WndProcTestLoop::new();
    let win = lp.create_window(
        WindowAttributes::default()
            .with_inner_size(LogicalSize::new(240.0, 100.0))
            .with_position(PhysicalPosition::new(100, 120)),
    );
    let hwnd = win.hwnd();
    let start_origin = window_origin(hwnd);

    let phases = RefCell::new(Vec::<(u64, TouchPhase)>::new());
    let origin_on_end = Cell::new(None::<(i32, i32)>);
    let skipped = Cell::new(0u32);
    let moves = RefCell::new(Vec::<(i32, i32)>::new());
    let _guard = HandlerGuard(&lp.active.runner_shared);
    // SAFETY: `_guard` clears the handler before locals drop.
    unsafe {
        lp.active.runner_shared.set_event_handler(|ev| {
            if let InternalEvent::WindowEvent { event: WindowEvent::Touch(t), .. } = ev {
                phases.borrow_mut().push((t.id, t.phase));
                if t.id == 41 && t.phase == TouchPhase::Moved {
                    win.drag_window().unwrap();
                } else if t.id == 41 && t.phase == TouchPhase::Ended {
                    origin_on_end.set(Some(window_origin(hwnd)));
                }
            }
        });
    }

    // 1. `WM_POINTERDOWN` is consumed without calling `drag_window()` (waiting for `TOUCH_SLOP`).
    let down = [touch_info(41, POINTER_FLAG_DOWN | POINTER_FLAG_INCONTACT, (200, 140))];
    assert!(dispatch_touch_frame(hwnd, &down, 41, true, &skipped, &moves));
    assert_eq!(skipped.get(), 41);
    assert_eq!(win.window_state_lock().touch_drag.active, None);

    // 2. Coalesced `WM_POINTERUPDATE` (reverse chronological): older sample crosses slop and calls
    //    `drag_window()` at (220, 140); newer sample at (255, 165) moves the window by (+35, +25)
    //    in the same batch without posting `WM_NCLBUTTONDOWN` or promoting to `DefWindowProcW`.
    skipped.set(0);
    let first_upd = [
        touch_info(41, POINTER_FLAG_UPDATE | POINTER_FLAG_INCONTACT, (255, 165)),
        touch_info(41, POINTER_FLAG_UPDATE | POINTER_FLAG_INCONTACT, (220, 140)),
    ];
    assert!(dispatch_touch_frame(hwnd, &first_upd, 41, false, &skipped, &moves));
    assert_eq!(skipped.get(), 41);
    assert_eq!(take_nc_down(hwnd), None);
    {
        let st = win.window_state_lock();
        assert_eq!(st.promoted_drag_pointer, None);
        assert!(!st.dragging);
        assert_eq!(st.touch_drag.active_move, None);
        assert_eq!(
            st.touch_drag.active,
            Some(ActiveTouchDrag { pointer_id: 41, last_screen: (255, 165) })
        );
    }
    assert_eq!(*moves.borrow(), [(35, 25)]);
    assert_eq!(window_origin(hwnd), (start_origin.0 + 35, start_origin.1 + 25));

    // 3. Subsequent coalesced `WM_POINTERUPDATE` (including negative deltas) stays out of
    //    `DefWindowProcW`, applies a single combined `SetWindowPos`, and suppresses `Moved`.
    assert!(!should_forward_pointer_to_def_proc(&mut win.window_state_lock(), WM_POINTERUPDATE, 41));
    skipped.set(0);
    moves.borrow_mut().clear();
    let second_upd = [
        touch_info(41, POINTER_FLAG_UPDATE | POINTER_FLAG_INCONTACT, (180, 150)),
        touch_info(41, POINTER_FLAG_UPDATE | POINTER_FLAG_INCONTACT, (210, 160)),
    ];
    assert!(dispatch_touch_frame(hwnd, &second_upd, 41, false, &skipped, &moves));
    assert_eq!(skipped.get(), 41);
    assert_eq!(*moves.borrow(), [(-75, -15)]);
    assert_eq!(window_origin(hwnd), (start_origin.0 - 40, start_origin.1 + 10));

    // 4. Coalesced `Moved` + `Ended` flushes the final delta BEFORE delivering `TouchPhase::Ended`,
    //    then clears `touch_drag.active` and `active_rune_pointers`.
    assert!(!should_forward_pointer_to_def_proc(&mut win.window_state_lock(), WM_POINTERUP, 41));
    skipped.set(0);
    moves.borrow_mut().clear();
    let end_frame = [
        touch_info(41, POINTER_FLAG_UP, (190, 155)),
        touch_info(41, POINTER_FLAG_UPDATE | POINTER_FLAG_INCONTACT, (190, 155)),
    ];
    assert!(dispatch_touch_frame(hwnd, &end_frame, 41, false, &skipped, &moves));
    assert_eq!(skipped.get(), 41);
    assert_eq!(*moves.borrow(), [(10, 5)]);
    let expected_end = (start_origin.0 - 30, start_origin.1 + 15);
    assert_eq!(origin_on_end.get(), Some(expected_end));
    assert_eq!(window_origin(hwnd), expected_end);
    {
        let st = win.window_state_lock();
        assert_eq!(st.touch_drag.active, None);
        assert!(!st.active_rune_pointers.contains(&41));
    }
    assert_eq!(
        *phases.borrow(),
        [(41, TouchPhase::Started), (41, TouchPhase::Moved), (41, TouchPhase::Ended)]
    );
}

#[test]
fn touch_drag_cancellation_and_capture_boundaries() {
    let mut lp = WndProcTestLoop::new();
    let win = lp.create_window(WindowAttributes::default().with_inner_size(LogicalSize::new(200.0, 80.0)));
    let hwnd = win.hwnd();
    let arm = |id: u32| {
        let mut st = win.window_state_lock();
        st.touch_drag.active = Some(ActiveTouchDrag { pointer_id: id, last_screen: (100, 50) });
        st.active_rune_pointers.push(id);
    };

    // `WM_POINTERCAPTURECHANGED` cancels `touch_drag` and returns `Value(0)` (not DefWindowProc).
    arm(7);
    let res = with_live_window(hwnd as isize, |wd| {
        // SAFETY: `hwnd` is a live test window on this thread.
        unsafe { handle_pointer_message(hwnd, WM_POINTERCAPTURECHANGED, 7, 0, wd) }
    })
    .expect("live window");
    assert!(matches!(res, Some(ProcResult::Value(0))));
    assert_eq!(win.window_state_lock().touch_drag.active, None);

    // `POINTER_FLAG_CANCELED` ends `touch_drag` and delivers `Cancelled`.
    arm(8);
    let skipped = Cell::new(0u32);
    let moves = RefCell::new(Vec::new());
    let cancel = [touch_info(8, POINTER_FLAG_CANCELED | POINTER_FLAG_UP, (120, 60))];
    assert!(dispatch_touch_frame(hwnd, &cancel, 8, false, &skipped, &moves));
    assert_eq!(win.window_state_lock().touch_drag.active, None);
    assert!(moves.borrow().is_empty());

    // `WM_POINTERUP` fallback when `GetPointerFrameInfoHistory` cannot resolve still clears drag.
    arm(9);
    let _ = with_live_window(hwnd as isize, |wd| {
        // SAFETY: `hwnd` is a live test window on this thread.
        unsafe { handle_pointer_message(hwnd, WM_POINTERUP, 9, 0, wd) }
    });
    assert_eq!(win.window_state_lock().touch_drag.active, None);

    // Fresh `WM_POINTERDOWN` with a reused `pointerId` clears stale `touch_drag` and is not forwarded.
    arm(10);
    assert!(!should_forward_pointer_to_def_proc(&mut win.window_state_lock(), WM_POINTERDOWN, 10));
    assert_eq!(win.window_state_lock().touch_drag.active, None);

    // A second finger starting mid-drag is forwarded to `DefWindowProcW` without clearing owner.
    arm(11);
    assert!(should_forward_pointer_to_def_proc(&mut win.window_state_lock(), WM_POINTERDOWN, 12));
    assert!(win.window_state_lock().touch_drag.owns(11));

    // Mouse `WM_CAPTURECHANGED` and `WM_SIZE(SIZE_RESTORED)` keep `touch_drag` alive.
    // SAFETY: synchronous messages to our live test `hwnd` on this thread.
    unsafe {
        SendMessageW(hwnd, WM_CAPTURECHANGED, 0, 0);
        assert!(win.window_state_lock().touch_drag.owns(11));
        SendMessageW(hwnd, WM_SIZE, SIZE_RESTORED as usize, pack_points(POINTS { x: 200, y: 80 }));
        assert!(win.window_state_lock().touch_drag.owns(11));
    }

    // Promoted left-down does not cancel `touch_drag`; a real mouse press does.
    with_live_window(hwnd as isize, |wd| {
        // SAFETY: `hwnd` is a live test window on this thread.
        unsafe {
            emit_button_down_with_extra(
                hwnd,
                pack_points(POINTS { x: 10, y: 10 }),
                wd,
                MouseButton::Left,
                ButtonDownKind::Left,
                (MI_WP_SIGNATURE | 0x80) as isize,
            );
        }
    });
    assert!(win.window_state_lock().touch_drag.owns(11));
    with_live_window(hwnd as isize, |wd| {
        // SAFETY: `hwnd` is a live test window on this thread.
        unsafe {
            emit_button_down_with_extra(
                hwnd,
                pack_points(POINTS { x: 10, y: 10 }),
                wd,
                MouseButton::Left,
                ButtonDownKind::Left,
                0,
            );
        }
    });
    assert_eq!(win.window_state_lock().touch_drag.active, None);

    // Lifecycle/focus/size-state messages cancel `touch_drag`.
    for (msg, wparam) in [
        (WM_CANCELMODE, 0usize),
        (WM_KILLFOCUS, 0),
        (WM_NCACTIVATE, 0),
        (WM_ENTERSIZEMOVE, 0),
        (WM_EXITSIZEMOVE, 0),
        (WM_SIZE, SIZE_MINIMIZED as usize),
        (WM_SIZE, SIZE_MAXIMIZED as usize),
    ] {
        arm(15);
        // SAFETY: synchronous message to our live test `hwnd` on this thread.
        unsafe { SendMessageW(hwnd, msg, wparam, 0) };
        assert_eq!(win.window_state_lock().touch_drag.active, None, "msg {msg:#x} must cancel");
    }

    // `WM_DESTROY` clears both `active` and `active_move`.
    {
        let mut st = win.window_state_lock();
        st.touch_drag.active = Some(ActiveTouchDrag { pointer_id: 16, last_screen: (1, 2) });
        st.touch_drag.active_move = Some((16, (3, 4)));
    }
    drop(lp);
    assert_eq!(win.window_state_lock().touch_drag.active, None);
    assert_eq!(win.window_state_lock().touch_drag.active_move, None);
}

#[test]
fn plan_os_drag_guards_and_buffered_move_isolation() {
    let mut state = WindowState::new(&WindowAttributes::default(), 1.0, Theme::Light, None);
    state.touch_drag.active_move = Some((3, (-400, 20)));

    // Fullscreen rejects and clears any active touch drag.
    state.fullscreen = Some(Fullscreen::Borderless(None));
    state.touch_drag.active = Some(ActiveTouchDrag { pointer_id: 3, last_screen: (-400, 20) });
    assert_eq!(plan_os_drag(&mut state, true, false, (4, 4)), OsDragAction::None);
    assert_eq!(state.touch_drag.active, None);
    state.touch_drag.active = Some(ActiveTouchDrag { pointer_id: 3, last_screen: (-400, 20) });
    assert_eq!(
        step_touch_drag_sample(&mut state, 3, TouchPhase::Moved, (-350, 40)),
        TouchDragSample::Pass
    );
    assert_eq!(state.touch_drag.active, None);
    state.fullscreen = None;

    // Existing mouse `pending_drag` or `promoted_drag_pointer` is never stolen by `active_move`.
    state.pending_drag = Some(PendingOsDrag { origin: (10, 10), threshold: (4, 4) });
    assert_eq!(plan_os_drag(&mut state, true, false, (4, 4)), OsDragAction::None);
    assert_eq!(state.touch_drag.active, None);
    state.pending_drag = None;
    state.promoted_drag_pointer = Some(99);
    assert_eq!(plan_os_drag(&mut state, true, false, (4, 4)), OsDragAction::None);
    assert_eq!(state.touch_drag.active, None);
    state.promoted_drag_pointer = None;

    // Held left mouse button keeps the mouse drag path instead of starting a touch drag.
    state.mouse.left_down_position = Some((10, 10));
    assert_eq!(plan_os_drag(&mut state, true, true, (4, 4)), OsDragAction::None);
    assert!(state.pending_drag.is_some());
    assert_eq!(state.touch_drag.active, None);
    state.pending_drag = None;
    state.mouse.left_down_position = None;

    // Starting a touch drag succeeds (including negative monitor coords) and blocks competitors.
    assert_eq!(
        plan_os_drag(&mut state, true, false, (4, 4)),
        OsDragAction::StartTouchDrag { pointer_id: 3, screen: (-400, 20) }
    );
    assert_eq!(plan_os_drag(&mut state, true, false, (4, 4)), OsDragAction::None);
    assert_eq!(plan_os_drag(&mut state, false, false, (0, 0)), OsDragAction::None);
    state.active_pointer_down = Some((4, (50, 50)));
    assert_eq!(plan_os_drag(&mut state, true, false, (4, 4)), OsDragAction::None);
    assert_eq!(state.promoted_drag_pointer, None);
    assert!(state.touch_drag.owns(3));

    // Re-entrant buffered `WM_POINTERUPDATE` does not inherit the outer `active_move`.
    let mut lp = WndProcTestLoop::new();
    let win = lp.create_window(WindowAttributes::default().with_inner_size(LogicalSize::new(200.0, 80.0)));
    let hwnd = win.hwnd();
    let buffered_saw = Cell::new(Some((u32::MAX, (0, 0))));
    let skipped = Cell::new(0u32);
    let moves = RefCell::new(Vec::new());
    let _guard = HandlerGuard(&lp.active.runner_shared);
    // SAFETY: `_guard` clears the handler before locals drop.
    unsafe {
        lp.active.runner_shared.set_event_handler(|ev| {
            if let InternalEvent::WindowEvent { event: WindowEvent::Touch(t), .. } = ev {
                if t.id == 80 {
                    assert_eq!(win.window_state_lock().touch_drag.active_move, Some((80, (30, 15))));
                    let inner = [touch_info(81, POINTER_FLAG_UPDATE | POINTER_FLAG_INCONTACT, (90, 90))];
                    let _ = dispatch_touch_frame(hwnd, &inner, 81, false, &skipped, &moves);
                } else if t.id == 81 {
                    buffered_saw.set(win.window_state_lock().touch_drag.active_move);
                }
            }
        });
    }
    let outer = [touch_info(80, POINTER_FLAG_UPDATE | POINTER_FLAG_INCONTACT, (30, 15))];
    assert!(dispatch_touch_frame(hwnd, &outer, 80, false, &skipped, &moves));
    assert_eq!(buffered_saw.get(), None);
    assert_eq!(win.window_state_lock().touch_drag.active_move, None);
}

#[test]
fn restored_drag_origin_keeps_proportional_anchor_and_negative_monitors() {
    let max_rect = RECT { left: 0, top: 0, right: 2000, bottom: 1200 };
    assert_eq!(restored_drag_origin(max_rect, 1000, (0, 20)), (0, 0));
    assert_eq!(restored_drag_origin(max_rect, 1000, (1000, 24)), (500, 0));
    assert_eq!(restored_drag_origin(max_rect, 1000, (2000, 16)), (1000, 0));
    // Clamps out-of-bounds horizontal pointer and above-top vertical offset.
    assert_eq!(restored_drag_origin(max_rect, 1000, (-50, -10)), (-50, -10));
    assert_eq!(restored_drag_origin(max_rect, 1000, (2500, 10)), (1500, 0));
    // Left/top secondary monitor with negative coordinates.
    let neg = RECT { left: -1920, top: -100, right: 0, bottom: 980 };
    assert_eq!(restored_drag_origin(neg, 960, (-960, -70)), (-1440, -100));
}

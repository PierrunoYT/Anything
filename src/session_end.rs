//! Holds up signing out and shutting down, and on macOS Quit in the Dock's menu, while the inline
//! editor has unsaved changes.
//!
//! Windows asks every top-level window with `WM_QUERYENDSESSION` and ends the process soon after
//! the answer; winit leaves the message to the default answer, "go ahead". So the main window is
//! subclassed: with unsaved changes it answers no, gives Windows a reason to show the user, and
//! has the app ask about the changes.
//!
//! macOS asks the application's delegate with `applicationShouldTerminate:`, for the Dock as for
//! logging out, and ends the process if there is no such method. winit's delegate has none, so it
//! is added to the delegate's class.

#[cfg(any(windows, target_os = "macos"))]
pub use platform::SessionEnd;
#[cfg(not(any(windows, target_os = "macos")))]
pub use stub::SessionEnd;

#[cfg(target_os = "macos")]
mod platform {
    use eframe::egui;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject, Imp, Sel};
    use objc2::{MainThreadMarker, class, ffi, msg_send, sel};
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// `NSApplicationTerminateReply`: go on running, or end the process.
    const TERMINATE_CANCEL: usize = 0;
    const TERMINATE_NOW: usize = 1;

    // Shared with the delegate's method. There is one application per process.
    static UNSAVED: AtomicBool = AtomicBool::new(false);
    /// Quitting was refused, and the app has not heard of it yet.
    static REFUSED: AtomicBool = AtomicBool::new(false);
    static CTX: OnceLock<egui::Context> = OnceLock::new();

    /// The method on the application's delegate, which stays for the life of the process.
    pub struct SessionEnd(());

    impl SessionEnd {
        /// `None` when the delegate cannot be asked to hold up quitting.
        pub fn watch(cc: &eframe::CreationContext<'_>) -> Option<SessionEnd> {
            MainThreadMarker::new()?;
            // SAFETY: on the main thread; both messages exist with these types, and `delegate`
            // may be nil.
            let delegate: Option<Retained<AnyObject>> = unsafe {
                let app: Retained<AnyObject> = msg_send![class!(NSApplication), sharedApplication];
                msg_send![&*app, delegate]
            };
            CTX.get_or_init(|| cc.egui_ctx.clone());
            add_method(delegate?.class()).then_some(SessionEnd(()))
        }

        pub fn set_unsaved(&self, unsaved: bool) {
            UNSAVED.store(unsaved, Ordering::Relaxed);
        }

        /// Whether quitting was refused since the last call.
        pub fn take_refused(&self) -> bool {
            REFUSED.swap(false, Ordering::Relaxed)
        }
    }

    /// Adds `applicationShouldTerminate:` to `class`. False if the class has one already.
    fn add_method(class: &AnyClass) -> bool {
        // SAFETY: the runtime calls the method with the signature its type encoding states:
        // `NSUInteger (id self, SEL _cmd, id sender)`, which is that of `should_terminate`.
        unsafe {
            let imp = std::mem::transmute::<unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject) -> usize, Imp>(should_terminate);
            let class = std::ptr::from_ref(class).cast_mut();
            ffi::class_addMethod(class, sel!(applicationShouldTerminate:), imp, c"Q@:@".as_ptr()).as_bool()
        }
    }

    unsafe extern "C-unwind" fn should_terminate(_this: *mut AnyObject, _cmd: Sel, _sender: *mut AnyObject) -> usize {
        if !UNSAVED.load(Ordering::Relaxed) {
            return TERMINATE_NOW;
        }
        REFUSED.store(true, Ordering::Relaxed);
        if let Some(ctx) = CTX.get() {
            ctx.request_repaint();
        }
        TERMINATE_CANCEL
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use objc2::runtime::ClassBuilder;

        #[test]
        fn quitting_is_refused_only_with_unsaved_changes() {
            // A delegate without the method, as winit's.
            let class = ClassBuilder::new(c"AnythingTestDelegate", class!(NSObject)).unwrap().register();
            assert!(add_method(class));
            // SAFETY: `new` is NSObject's, and the other method was added with these types.
            let ask = || unsafe {
                let delegate: Retained<AnyObject> = msg_send![class, new];
                let answer: usize = msg_send![&*delegate, applicationShouldTerminate: std::ptr::null_mut::<AnyObject>()];
                answer
            };
            let session_end = SessionEnd(());
            assert_eq!((ask(), session_end.take_refused()), (TERMINATE_NOW, false));
            session_end.set_unsaved(true);
            assert_eq!((ask(), session_end.take_refused()), (TERMINATE_CANCEL, true));
            assert!(!session_end.take_refused(), "told once");
            session_end.set_unsaved(false);
            assert_eq!((ask(), session_end.take_refused()), (TERMINATE_NOW, false));
        }
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod stub {
    pub struct SessionEnd;

    impl SessionEnd {
        pub fn watch(_cc: &eframe::CreationContext<'_>) -> Option<SessionEnd> {
            None
        }

        pub fn set_unsaved(&self, _unsaved: bool) {}

        pub fn take_refused(&self) -> bool {
            false
        }
    }
}

#[cfg(windows)]
mod platform {
    use eframe::egui;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use std::cell::Cell;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::Shutdown::{ShutdownBlockReasonCreate, ShutdownBlockReasonDestroy};
    use windows_sys::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
    use windows_sys::Win32::UI::WindowsAndMessaging::{IsIconic, SW_RESTORE, SW_SHOW, ShowWindow, WM_QUERYENDSESSION};
    use windows_sys::w;

    const SUBCLASS_ID: usize = 1;

    /// Shared with the window procedure, which runs on the same thread.
    struct State {
        ctx: egui::Context,
        unsaved: Cell<bool>,
        /// The session was refused to end, and Windows holds the reason.
        reason_given: Cell<bool>,
        /// The session was refused to end, and the app has not heard of it yet.
        refused: Cell<bool>,
    }

    /// The hook on the main window. Dropping it removes the hook. Not `Send`: a window can only be
    /// subclassed on its own thread.
    pub struct SessionEnd {
        hwnd: HWND,
        /// From `Box::into_raw`; owned by this struct and read by the window procedure.
        state: *mut State,
    }

    impl SessionEnd {
        /// Hooks the app's main window, which belongs to the calling thread.
        pub fn watch(cc: &eframe::CreationContext<'_>) -> Option<SessionEnd> {
            let RawWindowHandle::Win32(window) = cc.window_handle().ok()?.as_raw() else { return None };
            Self::hook(window.hwnd.get() as HWND, cc.egui_ctx.clone())
        }

        pub(super) fn hook(hwnd: HWND, ctx: egui::Context) -> Option<SessionEnd> {
            let state = Box::into_raw(Box::new(State {
                ctx,
                unsaved: Cell::new(false),
                reason_given: Cell::new(false),
                refused: Cell::new(false),
            }));
            let hook = SessionEnd { hwnd, state };
            // SAFETY: `state` stays allocated until `drop` has removed the subclass. On failure
            // (a window of another thread) nothing refers to it, and `hook` frees it.
            let hooked = unsafe { SetWindowSubclass(hwnd, Some(window_proc), SUBCLASS_ID, state as usize) } != 0;
            hooked.then_some(hook)
        }

        fn state(&self) -> &State {
            // SAFETY: `state` is allocated for as long as `self` lives, and only ever shared.
            unsafe { &*self.state }
        }

        /// Whether the session must not end now. Once it may, the reason Windows was given goes.
        pub fn set_unsaved(&self, unsaved: bool) {
            let state = self.state();
            state.unsaved.set(unsaved);
            if !unsaved && state.reason_given.take() {
                // SAFETY: plain Win32 call; a window that is gone only makes it fail.
                unsafe {
                    ShutdownBlockReasonDestroy(self.hwnd);
                }
            }
        }

        /// Whether the session was refused to end since the last call.
        pub fn take_refused(&self) -> bool {
            self.state().refused.take()
        }
    }

    impl Drop for SessionEnd {
        fn drop(&mut self) {
            self.set_unsaved(false);
            // SAFETY: removes the subclass, if the window still exists, so nothing reads `state`
            // afterwards; `state` came from `Box::into_raw` and is freed once, here.
            unsafe {
                RemoveWindowSubclass(self.hwnd, Some(window_proc), SUBCLASS_ID);
                drop(Box::from_raw(self.state));
            }
        }
    }

    unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM, _id: usize, state: usize) -> LRESULT {
        if msg == WM_QUERYENDSESSION {
            // SAFETY: the pointer `hook` passed, valid until `drop` has removed this procedure. It
            // is not used after this block, whose calls can handle other messages meanwhile.
            let refuse = unsafe {
                let state = &*(state as *const State);
                let refuse = state.unsaved.get();
                if refuse {
                    state.reason_given.set(true);
                    state.refused.set(true);
                    state.ctx.request_repaint();
                }
                refuse
            };
            if refuse {
                // Windows ends an app without a visible window however it answers, so a window in
                // the notification area is shown before answering rather than on the app's next pass.
                // SAFETY: plain Win32 calls on this thread's own window; the text is static.
                unsafe {
                    ShutdownBlockReasonCreate(hwnd, w!("A file you edited has unsaved changes."));
                    ShowWindow(hwnd, if IsIconic(hwnd) != 0 { SW_RESTORE } else { SW_SHOW });
                }
                return 0;
            }
        }
        // SAFETY: forwards the arguments this procedure was called with.
        unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use windows_sys::Win32::System::Shutdown::ShutdownBlockReasonQuery;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, IsWindowVisible, SendMessageW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
        };

        /// Signing out used to end Anything with the edits, also while its window was hidden.
        #[test]
        fn unsaved_changes_hold_up_the_end_of_the_session() {
            // SAFETY: an empty hidden window of a system class, destroyed below on this thread.
            let hwnd = unsafe {
                CreateWindowExW(
                    WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                    w!("STATIC"),
                    w!("Anything test"),
                    WS_POPUP,
                    0,
                    0,
                    0,
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null(),
                )
            };
            assert!(!hwnd.is_null());
            // SAFETY: plain Win32 calls on this thread's window; a null buffer asks for the length.
            let may_end = || unsafe { SendMessageW(hwnd, WM_QUERYENDSESSION, 0, 0) != 0 };
            // SAFETY: as above.
            let has_reason = || unsafe {
                let mut len = 0;
                ShutdownBlockReasonQuery(hwnd, std::ptr::null_mut(), &mut len) != 0
            };
            // SAFETY: as above.
            let visible = || unsafe { IsWindowVisible(hwnd) != 0 };

            let hook = SessionEnd::hook(hwnd, egui::Context::default()).expect("the window is this thread's");
            assert!(may_end());
            assert!(!hook.take_refused() && !visible() && !has_reason());

            hook.set_unsaved(true);
            assert!(!may_end());
            assert!(visible() && has_reason());
            assert!(hook.take_refused());
            assert!(!hook.take_refused());

            hook.set_unsaved(false);
            assert!(!has_reason());
            assert!(may_end());

            hook.set_unsaved(true);
            drop(hook);
            assert!(may_end(), "the hook is gone");
            // SAFETY: the window created above.
            unsafe {
                DestroyWindow(hwnd);
            }
        }
    }
}

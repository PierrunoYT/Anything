// Release builds are GUI-only (no console window); debug builds keep the console for panics.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod actions;
mod app;
mod hotkey;
mod index;
mod indexer;
mod memory;
mod mft;
mod mft_helper;
mod preview;
mod quick_bar;
mod search;
mod session_end;
mod util;
mod walk;
#[cfg(windows)]
mod watch;

use eframe::egui;

fn main() -> eframe::Result {
    memory::refill();
    // The elevated NTFS reader the window starts for fast indexing (see `mft_helper`).
    let mut args = std::env::args_os().skip(1);
    if args.next().is_some_and(|a| a == mft_helper::HELPER_ARG) {
        let pipe = args.next().unwrap_or_default();
        std::process::exit(mft_helper::run_helper(&pipe));
    }

    // Closing the window keeps Anything running in the notification area, so starting the same
    // executable again means "show me the window". Also when the first one is only just starting.
    if hotkey::defer_to_running_instance() {
        return Ok(());
    }

    #[cfg(unix)]
    if let Err(e) = index::restrict_data_dir() {
        eprintln!("Other users may be able to read {}: {e}", index::data_dir().display());
    }

    if cfg!(windows) {
        memory::commit_stack();
    }

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Anything")
            .with_inner_size([1200.0, 760.0])
            .with_min_inner_size([640.0, 400.0])
            .with_icon(app_icon()),
        persist_window: true,
        // The menu winit adds has a Quit item that ends the process on Cmd+Q without asking about
        // unsaved edits. Without it the key reaches the window, and the app quits properly.
        #[cfg(target_os = "macos")]
        event_loop_builder: Some(Box::new(|builder| {
            use winit::platform::macos::EventLoopBuilderExtMacOS;
            builder.with_default_menu(false);
        })),
        ..Default::default()
    };
    let result = memory::patiently(|| {
        eframe::run_native(
            "Anything",
            options,
            Box::new(|cc| {
                #[cfg(windows)]
                set_taskbar_icon(cc);
                Ok(Box::new(app::AnythingApp::new(cc)))
            }),
        )
    });
    // The window has gone, so waiting for the tray icon to be removed freezes nothing.
    hotkey::finish_shutdown();
    result
}

/// The window and taskbar icon, decoded from the PNG baked into the binary.
fn app_icon() -> egui::IconData {
    let img = image::load_from_memory(include_bytes!("../assets/logos/icon.png"))
        .expect("bundled icon is a valid PNG")
        .into_rgba8();
    let (width, height) = img.dimensions();
    egui::IconData { rgba: img.into_raw(), width, height }
}

/// egui only sets the small (title bar) icon; the taskbar shows the big one, so load that from the
/// icon resource `build.rs` embeds in the exe.
#[cfg(windows)]
fn set_taskbar_icon(cc: &eframe::CreationContext<'_>) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, ICON_BIG, IMAGE_ICON, LR_SHARED, LoadImageW, SM_CXICON, SM_CYICON, SendMessageW, WM_SETICON,
    };

    let Ok(handle) = cc.window_handle() else { return };
    let RawWindowHandle::Win32(win) = handle.as_raw() else { return };
    // SAFETY: plain Win32 calls on our own window; resource id 1 is the app icon (winresource's default).
    unsafe {
        let size = (GetSystemMetrics(SM_CXICON), GetSystemMetrics(SM_CYICON));
        // Shared: the system owns the handle and frees it with the module, so it is never leaked
        // and must not be destroyed. The big icon WM_SETICON replaces is not ours to destroy:
        // nothing has set one yet (winit sets only the small icon, eframe its own icons later), and
        // winit destroys the icons it creates itself.
        let icon = LoadImageW(GetModuleHandleW(std::ptr::null()), 1 as _, IMAGE_ICON, size.0, size.1, LR_SHARED);
        if !icon.is_null() {
            SendMessageW(win.hwnd.get() as _, WM_SETICON, ICON_BIG as usize, icon as isize);
        }
    }
}

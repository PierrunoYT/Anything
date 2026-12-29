//! Drawing with Direct3D 12 on Windows without usable OpenGL.
//!
//! OpenGL needs a graphics driver, which virtual machines and some remote sessions lack. Direct3D 12
//! is there without one, drawn by the processor (WARP). That takes it so long that frames queue up:
//! without waiting for them, the window shows what was typed many seconds ago.

use std::sync::OnceLock;
use std::time::Duration;

use eframe::egui_wgpu::{WgpuSetup, wgpu};

/// The device all windows draw with, when they use Direct3D 12.
static DEVICE: OnceLock<wgpu::Device> = OnceLock::new();

/// Settings for running with Direct3D 12.
pub fn use_direct3d(options: &mut eframe::NativeOptions) {
    options.renderer = eframe::Renderer::Wgpu;
    // Noise on every pixel against banding in gradients, which Anything has none of.
    options.dithering = false;
    if let WgpuSetup::CreateNew(setup) = &mut options.wgpu_options.wgpu_setup {
        setup.instance_descriptor.backends = wgpu::Backends::DX12;
        // Waiting for the swap chain holds up the window for up to a second a frame when drawing is
        // slow, and input with it. `finish_frame` waits instead.
        setup.instance_descriptor.backend_options.dx12.latency_waitable_object =
            wgpu::Dx12UseFrameLatencyWaitableObject::None;
    }
}

/// Remembers the device for `finish_frame`.
pub fn started(cc: &eframe::CreationContext<'_>) {
    if let Some(state) = &cc.wgpu_render_state {
        let _ = DEVICE.set(state.device.clone());
    }
}

/// Waits until the last frame has been drawn, so that they cannot queue up. Input that arrives
/// meanwhile is handled together by the next one. Does nothing with OpenGL.
pub fn finish_frame() {
    if let Some(device) = DEVICE.get() {
        // A lost device is reported when the next frame is drawn.
        let _ = device.poll(wgpu::PollType::Wait { submission_index: None, timeout: Some(Duration::from_secs(1)) });
    }
}

// Embeds the app icon in the Windows executable, so Explorer and the taskbar show it.
fn main() {
    println!("cargo:rerun-if-changed=assets/logos/icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        winresource::WindowsResource::new()
            .set_icon("assets/logos/icon.ico")
            .compile()
            .expect("failed to embed the app icon");
        if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
            // Windows gets the memory of a stack as the stack grows, and ends the process ("stack
            // overflow") when there is none. With this, every thread has its first 256 KiB from
            // the start (or does not start, which is handled). The first number is the most the
            // main thread's stack can grow to. See also `memory::commit_stack`.
            println!("cargo:rustc-link-arg-bins=/STACK:2097152,262144");
        }
    }
}

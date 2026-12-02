//! Embeds a Windows manifest in usbmirror.exe asking for version 6 of the
//! common controls, so the volume slider looks like a current Windows slider
//! instead of the Windows 95 one. Only the MSVC linker (used for releases)
//! understands these options; other builds just get the old look.

fn main() {
    let windows = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows");
    let msvc = std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc");
    if windows && msvc {
        println!("cargo:rustc-link-arg-bin=usbmirror=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bin=usbmirror=/MANIFESTDEPENDENCY:type='win32' \
             name='Microsoft.Windows.Common-Controls' version='6.0.0.0' \
             processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'"
        );
    }
    println!("cargo:rerun-if-changed=build.rs");
}

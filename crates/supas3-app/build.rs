// SPDX-License-Identifier: AGPL-3.0-or-later
//! Gives the Windows executable its icon, version details, and Hybrid CRT link
//! settings so clean Windows installations never require `VCRUNTIME140.dll`.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../../packaging/icons/supas3.ico");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let target_features = std::env::var("CARGO_CFG_TARGET_FEATURE").unwrap_or_default();

    if target_os == "windows"
        && target_env == "msvc"
        && target_features.split(',').any(|f| f == "crt-static")
    {
        // Microsoft Hybrid CRT: keep `libvcruntime` and `libcmt` statically
        // linked (configured via `+crt-static` in `.cargo/config.toml`) so
        // `VCRUNTIME140.dll` is never required, while linking dynamically
        // against the Windows 10/11 OS-inbox Universal CRT (`ucrt.lib`).
        println!("cargo:rustc-link-arg-bins=/NODEFAULTLIB:libucrt.lib");
        println!("cargo:rustc-link-arg-bins=/DEFAULTLIB:ucrt.lib");
        println!("cargo:rustc-link-arg-bins=/NODEFAULTLIB:vcruntime.lib");
        println!("cargo:rustc-link-arg-bins=/NODEFAULTLIB:msvcrt.lib");
    }

    #[cfg(windows)]
    if target_os == "windows" {
        let mut resource = winresource::WindowsResource::new();
        resource
            .set_icon("../../packaging/icons/supas3.ico")
            .set("ProductName", "supaS3")
            .set("FileDescription", "supaS3")
            .set("LegalCopyright", "supaS3 contributors. AGPL-3.0-or-later.");
        resource
            .compile()
            .expect("the Windows resources could not be compiled");
    }
}

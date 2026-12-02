fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // Match Linux/macOS 8 MiB main-thread stack on Windows (MSVC defaults to 1 MiB,
    // which overflows when constructing/dispatching the full CLI command tree in debug builds).
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        match std::env::var("CARGO_CFG_TARGET_ENV").as_deref() {
            Ok("msvc") => println!("cargo:rustc-link-arg-bin=hanzo=/STACK:8388608"),
            Ok("gnu") => println!("cargo:rustc-link-arg-bin=hanzo=-Wl,--stack,8388608"),
            _ => {}
        }
    }
}

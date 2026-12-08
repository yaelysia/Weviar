fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rerun-if-changed=src/system/windows_gpu.cpp");
        cc::Build::new().cpp(true).file("src/system/windows_gpu.cpp").compile("wevia_windows_gpu");
    }
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rerun-if-changed=src/system/darwin_socket.c");
        cc::Build::new()
            .file("src/system/darwin_socket.c")
            .compile("wevia_darwin_socket");
    }
}

fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rerun-if-changed=src/system/darwin_socket.c");
        cc::Build::new()
            .file("src/system/darwin_socket.c")
            .compile("wevia_darwin_socket");
    }
}

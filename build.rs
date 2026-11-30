fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    println!("cargo:rerun-if-changed=build.rs");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/icon.ico");
        res.set("ProductName", "True Stereo");
        res.set(
            "FileDescription",
            "True Stereo — Native Dual-Device Stereo Audio Aggregator",
        );
        res.set("OriginalFilename", "true-stereo.exe");
        res.set("LegalCopyright", "Copyright (c) 2026 AyoGG123 (MIT License)");
        if let Err(err) = res.compile() {
            panic!("Failed to embed Windows icon/version resource: {err}");
        }
    }
}

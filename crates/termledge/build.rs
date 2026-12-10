fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rerun-if-changed=../../assets/icons/termledge.ico");
        let mut res = winresource::WindowsResource::new();
        res.set_icon("../../assets/icons/termledge.ico");
        res.set("ProductName", "TermLedge");
        res.set("FileDescription", "TermLedge Terminal & SSH Manager");
        // When cross-compiling to Windows from Linux/macOS (e.g. cargo-xwin),
        // point winresource at the installed GNU/LLVM windres & ar tools.
        if cfg!(not(windows)) {
            res.set_windres_path("x86_64-w64-mingw32-windres");
            res.set_ar_path("x86_64-w64-mingw32-ar");
        }
        res.compile().expect("failed to compile Windows icon resource");
    }
}

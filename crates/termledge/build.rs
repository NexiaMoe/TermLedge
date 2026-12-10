fn main() {
    #[cfg(windows)]
    {
        println!("cargo:rerun-if-changed=../../assets/icons/termledge.ico");
        let mut res = winresource::WindowsResource::new();
        res.set_icon("../../assets/icons/termledge.ico");
        res.set("ProductName", "TermLedge");
        res.set("FileDescription", "TermLedge Terminal & SSH Manager");
        res.compile().expect("failed to compile Windows icon resource");
    }
}

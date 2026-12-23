fn main() {
    #[cfg(windows)]
    {
        println!("cargo:rerun-if-changed=assets/app_icon.ico");
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/app_icon.ico");
        res.set("ProductName", "Voices of War Director");
        res.set(
            "FileDescription",
            "Pure-Rust Infinite Pre-Battle Speech Player & Desktop DSP Mixer",
        );
        if let Err(e) = res.compile() {
            panic!("Failed to compile Windows icon resource: {}", e);
        }
    }
}

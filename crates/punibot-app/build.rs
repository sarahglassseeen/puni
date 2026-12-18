fn main() {
    println!("cargo:rerun-if-changed=../../assets/icon.ico");
    #[cfg(windows)]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("../../assets/icon.ico");
        res.set("ProductName", "PUNI");
        res.set("FileDescription", "PUNI desktop AI assistant");
        let _ = res.compile();
    }
}

fn main() {
    #[cfg(target_os = "windows")]
    {
        let mut res = winres::WindowsResource::new();
        res.set_icon("assets/netdog.ico");
        res.set("ProductName", "NetDog");
        res.set("FileDescription", "NetDog 网络丢包与网速监控 (Rust + GPUI)");
        let _ = res.compile();
    }
}

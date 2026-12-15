//! On Windows, the exe gets the same product name and version as the app: Windows shows them in the
//! file's properties, and the code signing checks them on every file it signs.

fn main() {
    #[cfg(windows)]
    {
        let version = std::env::var("CARGO_PKG_VERSION").unwrap();
        let mut res = tauri_winres::WindowsResource::new();
        res.set("ProductName", "Whilo Trace")
            .set("FileDescription", "Whilo Trace command line")
            .set("CompanyName", "Whilo Labs")
            .set("LegalCopyright", "Copyright (c) 2026 Firat Baghirli")
            .set("OriginalFilename", "whilo-trace-cli.exe")
            .set("ProductVersion", &version)
            .set("FileVersion", &version);
        res.compile()
            .expect("version information of whilo-trace-cli.exe");
    }
}

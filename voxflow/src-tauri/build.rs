fn main() {
    tauri_build::build();

    // Tauri links its generated Common Controls v6 manifest to binaries only.
    // The standalone WebView2 test also needs it for TaskDialogIndirect.
    if cfg!(feature = "overlay-qa")
        && std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
    {
        let resource =
            std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("resource.lib");
        assert!(resource.is_file(), "missing Tauri Windows resource");
        println!("cargo:rustc-link-arg-tests={}", resource.display());
    }
}

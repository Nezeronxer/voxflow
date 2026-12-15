fn stage_linux_asr() {
    use std::{env, fs, path::PathBuf};
    let runtime =
        PathBuf::from(env::var_os("DEP_TRANSCRIBE_CPP_RUNTIME_DIR").expect("transcribe runtime"));
    let modules =
        PathBuf::from(env::var_os("DEP_TRANSCRIBE_CPP_MODULE_DIR").expect("ggml CPU modules"));
    let dest = PathBuf::from("resources/asr-linux");
    fs::create_dir_all(&dest).unwrap();
    let mut cpu = 0;
    for dir in [runtime, modules]
        .into_iter()
        .collect::<std::collections::BTreeSet<_>>()
    {
        for file in fs::read_dir(dir).unwrap() {
            let file = file.unwrap();
            let name = file.file_name();
            let lib = name.to_string_lossy();
            if (lib.starts_with("libggml") || lib.starts_with("libtranscribe"))
                && lib.contains(".so")
            {
                fs::copy(file.path(), dest.join(&name)).unwrap();
                cpu += usize::from(lib.starts_with("libggml-cpu"));
            }
        }
    }
    assert!(cpu > 0, "Не найдены модули распознавания для CPU");
    // RPATH нужен и транзитивным зависимостям libtranscribe. Первым идёт путь пакета.
    println!("cargo:rustc-link-arg=-Wl,--disable-new-dtags,-rpath,$ORIGIN/../lib/VoxFlow/resources/asr-linux:$ORIGIN/resources/asr-linux:$ORIGIN/build/resources/asr-linux");
}

fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        stage_linux_asr();
    }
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

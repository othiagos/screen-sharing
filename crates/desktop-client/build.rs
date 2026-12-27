//! Build script for the desktop client (i18n rerun tracking, NASM SIMD check, Windows resources).

fn main() {
    println!("cargo:rerun-if-changed=locales");
    if let Ok(entries) = std::fs::read_dir("locales") {
        for entry in entries.flatten() {
            println!("cargo:rerun-if-changed={}", entry.path().display());
        }
    }
    println!("cargo:rerun-if-changed=icons/app.rc");
    println!("cargo:rerun-if-changed=icons/icon.ico");
    println!("cargo:rerun-if-changed=icons/icon.png");
    println!("cargo:rerun-if-changed=icons/32x32.png");
    println!("cargo:rerun-if-changed=icons/128x128.png");
    println!("cargo:rerun-if-changed=../../packaging/linux/com.screenshare.client.desktop");
    println!("cargo:rerun-if-env-changed=PATH");
    println!("cargo:rerun-if-env-changed=OPENH264_NO_ASM");

    let target_arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    if matches!(target_arch.as_str(), "x86" | "x86_64")
        && std::env::var_os("OPENH264_NO_ASM").is_none()
    {
        let has_nasm = std::process::Command::new("nasm")
            .arg("-v")
            .output()
            .is_ok_and(|o| o.status.success());
        if !has_nasm {
            println!(
                "cargo:warning=NASM nao encontrado no PATH: OpenH264 sera compilado sem assembly x86 SIMD (~3x mais lento). Instale `nasm` para desempenho maximo."
            );
        }
    }

    #[cfg(windows)]
    compile_windows_resources();
}

#[cfg(windows)]
fn compile_windows_resources() {
    use std::path::PathBuf;

    let Some(out_dir) = std::env::var_os("OUT_DIR").map(PathBuf::from) else {
        eprintln!("OUT_DIR environment variable is not set");
        std::process::exit(1);
    };
    let Some(manifest_dir) = std::env::var_os("CARGO_MANIFEST_DIR").map(PathBuf::from) else {
        eprintln!("CARGO_MANIFEST_DIR environment variable is not set");
        std::process::exit(1);
    };

    let icon_path = manifest_dir
        .join("icons")
        .join("icon.ico")
        .to_string_lossy()
        .replace('\\', "/");
    let pkg_version = env!("CARGO_PKG_VERSION");
    let ver_major = env!("CARGO_PKG_VERSION_MAJOR");
    let ver_minor = env!("CARGO_PKG_VERSION_MINOR");
    let ver_patch = env!("CARGO_PKG_VERSION_PATCH");

    let rc_content = format!(
        r#"1 ICON "{icon_path}"

1 VERSIONINFO
FILEVERSION {ver_major},{ver_minor},{ver_patch},0
PRODUCTVERSION {ver_major},{ver_minor},{ver_patch},0
FILEOS 0x40004
FILETYPE 0x1
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904B0"
        BEGIN
            VALUE "FileDescription", "Screen Share\0"
            VALUE "FileVersion", "{pkg_version}\0"
            VALUE "InternalName", "screen-share\0"
            VALUE "LegalCopyright", "GPL-3.0-only\0"
            VALUE "OriginalFilename", "screen-share.exe\0"
            VALUE "ProductName", "Screen Share\0"
            VALUE "ProductVersion", "{pkg_version}\0"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x0409, 1200
    END
END
"#
    );

    let rc_path = out_dir.join("screen_share_app.rc");
    if let Err(err) = std::fs::write(&rc_path, rc_content) {
        eprintln!("failed to write generated Windows resource file: {err}");
        std::process::exit(1);
    }

    if let Err(err) = embed_resource::compile(&rc_path, embed_resource::NONE).manifest_optional() {
        eprintln!("failed to compile Windows icon/version resource: {err:?}");
        std::process::exit(1);
    }
}

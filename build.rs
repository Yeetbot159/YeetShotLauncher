fn main() {
    // (The BFRES model optimiser's private Python runtime, built by CI into a zip and embedded in the launcher. A
    // launcher built without it still carries the scripts and can use a system Python; the release ships it.)
    let runtime = std::path::Path::new(&std::env::var("OUT_DIR").expect("OUT_DIR is set"))
        .join("optimiser-runtime.bin");
    println!("cargo:rerun-if-env-changed=YEETSHOT_OPTIMISER_RUNTIME");
    match std::env::var_os("YEETSHOT_OPTIMISER_RUNTIME") {
        Some(path) if !path.is_empty() => {
            let path = std::path::PathBuf::from(path);
            println!("cargo:rerun-if-changed={}", path.display());
            std::fs::copy(&path, &runtime).unwrap_or_else(|e| {
                panic!(
                    "could not embed the optimiser runtime {}: {e}",
                    path.display()
                )
            });
        }
        _ => std::fs::write(&runtime, b"").expect("write the empty optimiser runtime"),
    }
    println!(
        "cargo:rustc-env=YEETSHOT_OPTIMISER_RUNTIME={}",
        runtime.display()
    );
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rerun-if-changed=assets/windows/launcher.rc");
        println!("cargo:rerun-if-changed=assets/windows/app.manifest");
        println!("cargo:rerun-if-changed=assets/YeetShot.ico");
        println!("cargo:rerun-if-changed=assets/YeetShot-hero.ico");
        println!("cargo:rerun-if-env-changed=LONGSHOT_TAG");
        // The version resource names the release, so it is appended to the checked-in script.
        let tag = std::env::var("LONGSHOT_TAG").unwrap_or_else(|_| "dev".into());
        let mut script = std::fs::read_to_string("assets/windows/launcher.rc")
            .expect("read the resource script");
        script.push_str(&version_info(&tag));
        let out = std::path::Path::new(&std::env::var("OUT_DIR").expect("OUT_DIR is set"))
            .join("launcher.rc");
        std::fs::write(&out, script).expect("write the resource script");
        embed_resource::compile(out, embed_resource::NONE)
            .manifest_required()
            .expect("embed the launcher icon and manifest");
    }
}

/// What Windows shows in the file's properties: the product, the publisher and the release.
fn version_info(tag: &str) -> String {
    let [major, minor, patch] = version_numbers(tag);
    format!(
        r#"
1 VERSIONINFO
FILEVERSION {major},{minor},{patch},0
PRODUCTVERSION {major},{minor},{patch},0
FILEFLAGSMASK 0x3fL
FILEOS 0x40004L
FILETYPE 0x1L
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904b0"
        BEGIN
            VALUE "CompanyName", "Yeetbot159"
            VALUE "FileDescription", "YeetShot"
            VALUE "FileVersion", "{tag}"
            VALUE "InternalName", "LongshotLauncher"
            VALUE "LegalCopyright", "Free software under GPL-3.0-or-later"
            VALUE "OriginalFilename", "LongshotLauncher.exe"
            VALUE "ProductName", "YeetShot"
            VALUE "ProductVersion", "{tag}"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x409, 1200
    END
END
"#
    )
}

/// The numeric version: a stable `vX.Y.Z` is X.Y.Z, a `nightly-<count>-<commit>` is 0.0.<count>,
/// and any other build is 0.0.0.
fn version_numbers(tag: &str) -> [u16; 3] {
    if let Some(count) = tag.strip_prefix("nightly-") {
        let count = count.split('-').next().and_then(|n| n.parse().ok());
        return [0, 0, count.unwrap_or(0)];
    }
    let parts: Option<Vec<u16>> = tag
        .strip_prefix('v')
        .and_then(|v| v.split('.').map(|n| n.parse().ok()).collect());
    parts.and_then(|p| p.try_into().ok()).unwrap_or_default()
}

fn main() {
    let mut attributes = tauri_build::Attributes::new();

    // tauri-winres normally embeds the manifest only in binaries that compile
    // its generated resource. Libtest binaries also import comctl32 v6 APIs,
    // but do not get that resource, so Windows cannot resolve their imports.
    // Disable tauri's resource manifest on MSVC and let the linker embed the
    // same application manifest in every binary, including test executables.
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        attributes = attributes
            .windows_attributes(tauri_build::WindowsAttributes::new_without_app_manifest());
        let manifest =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("windows-app-manifest.xml");
        println!("cargo:rerun-if-changed={}", manifest.display());
        println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg=/MANIFESTINPUT:{}", manifest.display());
    }

    // GNU keeps tauri-winres's existing manifest embedding behavior.
    tauri_build::try_build(attributes).expect("failed to run tauri-build");
}

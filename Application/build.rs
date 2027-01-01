// Embed resources/app.ico into the exe via a Windows resource script
// compiled by the Windows SDK resource compiler (rc.exe). This icon is
// shown by Explorer for the exe itself, in shortcuts and in the pinned
// taskbar. The runtime window/taskbar icon is set separately in main.rs
// (eframe ViewportBuilder::with_icon). Do NOT try the MSVC /ICON: linker
// flag (LNK4044 – link.exe does not recognise it); a .rc resource is the
// way.
//
// Since 2026-12-31 (plan item 7.2) this uses embed-resource instead of the
// abandoned winres 0.1: build.rs writes the .rc itself (into OUT_DIR) and
// embed-resource compiles it with rc.exe – located through the registry
// (HKLM "Windows Kits\Installed Roots" -> KitsRoot10 -> bin\<ver>\x64) or
// the Windows SDK directory; the RC / RC_<TARGET> env vars override that.
// The .rc content mirrors winres' default output – the icon statement plus
// the VERSIONINFO block winres derived from the CARGO_PKG_* variables – so
// the exe's Explorer/Details metadata is unchanged by the swap.
use std::{env, fs, path::Path};

fn main() {
    // embed-resource emits no rerun-if-changed annotation of its own (see
    // its README errata); without one here Cargo would rescan the whole
    // package root on every build instead of tracking the icon.
    println!("cargo:rerun-if-changed=resources/app.ico");
    // The VERSIONINFO block below embeds the package version, so a
    // Cargo.toml version bump must re-run this script too.
    println!("cargo:rerun-if-changed=Cargo.toml");

    // Version strings from CARGO_PKG_VERSION and numeric
    // FILEVERSION/PRODUCTVERSION as major, minor, patch, build (= 0; the
    // winres default ignored the pre-release part too). FileDescription /
    // ProductName are NOT the package name: Explorer would then show the
    // lowercase "gimma-vid", while the brand in the UI is "GimmaVid" –
    // hardcoded here instead (plan item E6).
    const BRAND: &str = "GimmaVid";
    let version = env::var("CARGO_PKG_VERSION").expect("CARGO_PKG_VERSION not set by Cargo");
    let num = |var: &str| {
        env::var(var)
            .ok()
            .and_then(|v| v.parse::<u16>().ok())
            .unwrap_or(0)
    };
    let (major, minor, patch) = (
        num("CARGO_PKG_VERSION_MAJOR"),
        num("CARGO_PKG_VERSION_MINOR"),
        num("CARGO_PKG_VERSION_PATCH"),
    );

    let rc = format!(
        r#"#pragma code_page(65001)
1 VERSIONINFO
FILEVERSION {major}, {minor}, {patch}, 0
PRODUCTVERSION {major}, {minor}, {patch}, 0
FILEOS 0x40004
FILETYPE 0x1
FILESUBTYPE 0x0
FILEFLAGSMASK 0x3f
FILEFLAGS 0x0
{{
BLOCK "StringFileInfo"
{{
BLOCK "000004b0"
{{
VALUE "FileDescription", "{BRAND}"
VALUE "ProductVersion", "{version}"
VALUE "FileVersion", "{version}"
VALUE "ProductName", "{BRAND}"
}}
}}
BLOCK "VarFileInfo" {{
VALUE "Translation", 0x0, 0x04b0
}}
}}
// Icon with name id 1 (winres' set_icon convention): rc.exe expands the
// .ico into the RT_ICON + RT_GROUP_ICON pair that Explorer, shortcuts and
// the pinned taskbar look for. The path is relative to the crate root –
// the working directory cargo gives build scripts.
1 ICON "resources/app.ico"
"#,
    );

    let out_dir = env::var("OUT_DIR").expect("OUT_DIR not set by Cargo");
    let rc_path = Path::new(&out_dir).join("app.rc");
    fs::write(&rc_path, rc).expect("failed to write the Windows resource script");

    // Compile app.rc with rc.exe into OUT_DIR/app.lib and pass it to the
    // linker for every binary (cargo:rustc-link-arg-bins). manifest_required
    // rather than the README's "cosmetic" manifest_optional: the icon is a
    // hard requirement of this build – winres' compile() failed the build
    // too – so a missing rc.exe or a failed rc.exe run must not silently
    // ship an icon-less exe.
    embed_resource::compile(&rc_path, embed_resource::NONE)
        .manifest_required()
        .expect("failed to compile Windows resources (app.ico)");
}

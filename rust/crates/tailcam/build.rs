//! On macOS, give the executable an identity and a reason for wanting the
//! camera.
//!
//! macOS will not let a program open a camera unless it says why, in an
//! `Info.plist`. An app bundle has one; a bare executable started by launchd
//! has none, and is refused. The linker can carry the same file inside the
//! executable itself, which is what this asks it to do.

fn main() {
    println!("cargo:rerun-if-changed=macos/Info.plist");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    let Ok(manifest) = std::env::var("CARGO_MANIFEST_DIR") else { return };
    let plist = std::path::Path::new(&manifest).join("macos").join("Info.plist");
    println!("cargo:rustc-link-arg-bins=-Wl,-sectcreate,__TEXT,__info_plist,{}", plist.display());
}

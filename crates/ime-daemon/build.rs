use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let icon_path = manifest_dir.join("..").join("..").join("assets").join("icon.ico");
    println!("cargo:rerun-if-changed={}", icon_path.display());

    if !icon_path.exists() {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let rc_path = out_dir.join("yelu_icon.rc");
    let res_path = out_dir.join("yelu_icon.res");

    // Escape backslashes for Windows RC syntax
    let escaped = icon_path.to_string_lossy().replace('\\', "\\\\");
    fs::write(&rc_path, format!("1 ICON \"{escaped}\"\n")).expect("write yelu_icon.rc");

    let status = Command::new("rc.exe")
        .arg("/nologo")
        .arg("/fo")
        .arg(&res_path)
        .arg(&rc_path)
        .status()
        .expect("failed to invoke Windows SDK rc.exe to embed assets/icon.ico");
    assert!(status.success(), "rc.exe failed with {status}");

    println!("cargo:rustc-link-arg-bins={}", res_path.display());
}

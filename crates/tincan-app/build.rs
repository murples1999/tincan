use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    slint_build::compile("ui/main.slint").expect("Failed to compile Slint UI");

    println!("cargo:rerun-if-changed=../../assets/tincan.ico");
    println!("cargo:rerun-if-changed=../../assets/tincan.rc");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
        let res_obj = out_dir.join("tincan_res.o");
        let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
        let assets_dir = manifest_dir.join("..").join("..").join("assets");
        let rc_file = assets_dir.join("tincan.rc");

        let windres = if Command::new("x86_64-w64-mingw32-windres")
            .arg("--version")
            .output()
            .is_ok()
        {
            Some("x86_64-w64-mingw32-windres")
        } else if Command::new("windres").arg("--version").output().is_ok() {
            Some("windres")
        } else {
            None
        };

        if let Some(tool) = windres {
            let status = Command::new(tool)
                .current_dir(&assets_dir)
                .args([
                    rc_file.to_str().unwrap(),
                    "-O",
                    "coff",
                    "-o",
                    res_obj.to_str().unwrap(),
                ])
                .status();
            if let Ok(s) = status {
                if s.success() {
                    println!("cargo:rustc-link-arg={}", res_obj.display());
                }
            }
        }
    }
}

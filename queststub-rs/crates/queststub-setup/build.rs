use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=resource.rc");
    println!("cargo:rerun-if-changed=app.manifest");
    println!("cargo:rerun-if-changed=../../../Assets/questlogo.ico");
    println!("cargo:rerun-if-changed=../../../Assets/questlogo.png");
    println!("cargo:rerun-if-env-changed=QUESTSTUB_RELEASE_BASE");

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let res_obj = out_dir.join("resource.o");
    let status = Command::new("windres")
        .args(["resource.rc", "-O", "coff", "-o"])
        .arg(&res_obj)
        .status()
        .expect("failed to run windres");
    assert!(status.success(), "windres failed");
    println!("cargo:rustc-link-arg={}", res_obj.display());
}

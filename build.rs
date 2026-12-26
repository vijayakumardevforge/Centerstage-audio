use std::env;
use std::path::PathBuf;
use std::process::Command;

fn find_windres() -> Option<PathBuf> {
    if let Ok(path_var) = env::var("PATH") {
        for dir in env::split_paths(&path_var) {
            let cand = dir.join("windres.exe");
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    if let Ok(local_app) = env::var("LOCALAPPDATA") {
        let winget_pkgs = PathBuf::from(local_app).join("Microsoft").join("WinGet").join("Packages");
        if let Ok(entries) = std::fs::read_dir(winget_pkgs) {
            for ent in entries.flatten() {
                let p = ent.path();
                if p.file_name()
                    .and_then(|n| n.to_str())
                    .map_or(false, |n| n.contains("WinLibs"))
                {
                    let cand = p.join("mingw64").join("bin").join("windres.exe");
                    if cand.is_file() {
                        return Some(cand);
                    }
                }
            }
        }
    }
    None
}

fn main() {
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=assets/centerstage.ico");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let rc_path = manifest_dir.join("assets").join("app.rc");
    let ico_path = manifest_dir.join("assets").join("centerstage.ico");
    if !rc_path.is_file() || !ico_path.is_file() {
        return;
    }

    if let Some(windres) = find_windres() {
        let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
        let res_obj = out_dir.join("centerstage_res.o");
        let status = Command::new(&windres)
            .args([
                "-O",
                "coff",
                "-I",
                manifest_dir.join("assets").to_str().unwrap(),
                "-i",
                rc_path.to_str().unwrap(),
                "-o",
                res_obj.to_str().unwrap(),
            ])
            .status();
        if let Ok(st) = status {
            if st.success() && res_obj.is_file() {
                println!("cargo:rustc-link-arg={}", res_obj.display());
            }
        }
    }
}

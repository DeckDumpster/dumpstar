//! Compiles every file under `data/remedial/` into the crate as
//! `REMEDIAL_FILES`, `(repo-relative path, contents)` sorted by path, so an
//! official page applied under other remedial data is applied again.

use std::path::{Path, PathBuf};

const DIR: &str = "data/remedial";

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display())) {
        let path = entry.unwrap().path();
        if path.is_dir() {
            walk(&path, out);
        } else {
            out.push(path);
        }
    }
}

fn main() {
    let root = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("../..");
    println!("cargo:rerun-if-changed=../../{DIR}");

    let mut files = Vec::new();
    walk(&root.join(DIR), &mut files);
    files.sort();

    let mut out = String::from("const REMEDIAL_FILES: &[(&str, &[u8])] = &[\n");
    for file in files {
        let path = file.strip_prefix(&root).unwrap().to_str().unwrap();
        let from_manifest = format!("/../../{path}");
        out.push_str(&format!(
            "    ({path:?}, include_bytes!(concat!(env!(\"CARGO_MANIFEST_DIR\"), {from_manifest:?}))),\n"
        ));
    }
    out.push_str("];\n");
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    std::fs::write(out_dir.join("remedial.rs"), out).unwrap();
}

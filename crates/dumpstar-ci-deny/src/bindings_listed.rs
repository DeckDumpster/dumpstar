//! A `derive(TS)` type that its crate's `src/ts_bindings.rs` does not pass to `export_all!`
//! gets no binding, or keeps a stale one, and no other test fails. This refuses it by the
//! file and line of its derive, over every crate under `crates/`.

use std::collections::HashSet;
use std::path::Path;

use crate::stamped::{Attribute, VENDORED, attributes, code_only, line_of, rust_files, skip_ws};

/// The name of each `struct` or `enum` that derives `TS`, with the 1-based line of that
/// `#[derive(`.
fn derived_ts_types(src: &str) -> Vec<(String, usize)> {
    let code = code_only(src);
    let mut found = Vec::new();
    // The line of the `TS` derive in the attribute run being read, and where the run
    // would continue.
    let mut derive_line = None;
    let mut run_end = 0;
    for Attribute { start, end, text } in attributes(&code) {
        if skip_ws(&code, run_end) != start {
            derive_line = None;
        }
        run_end = end;
        let derives_ts = text
            .strip_prefix("derive(")
            .and_then(|rest| rest.strip_suffix(")]"))
            .is_some_and(|args| args.split(',').any(|a| a == "TS" || a == "ts_rs::TS"));
        if derives_ts {
            derive_line = Some(line_of(&code, start));
        }
        // Only the run's last attribute is followed by the item itself.
        if let Some(line) = derive_line
            && let Some(name) = type_name(&code[end..])
        {
            found.push((name, line));
        }
    }
    found
}

/// The name of the `struct` or `enum` that `code` opens with, after any visibility.
fn type_name(code: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(code).ok()?.trim_start();
    let text = match text.strip_prefix("pub") {
        Some(rest) => match rest.trim_start().strip_prefix('(') {
            Some(scope) => scope.split_once(')')?.1,
            None => rest,
        },
        None => text,
    };
    let mut words = text
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty());
    matches!(words.next()?, "struct" | "enum")
        .then(|| words.next().map(String::from))
        .flatten()
}

/// The type name of each `crate::` path given to `export_all!`.
fn listed_types(src: &str) -> Vec<String> {
    let code = String::from_utf8_lossy(&code_only(src)).into_owned();
    code.split("export_all!")
        .skip(1)
        .filter_map(|call| call.trim_start().strip_prefix('(')?.split_once(')'))
        .flat_map(|(args, _)| args.split(','))
        .filter_map(|arg| arg.trim().strip_prefix("crate::"))
        .filter_map(|path| path.rsplit("::").next())
        .map(String::from)
        .collect()
}

#[test_id(t6v12ae)]
#[test]
fn a_ts_derive_is_found_on_its_type_and_only_as_a_whole_argument() {
    let src = r##"#[derive(Debug, ts_rs::TS)]
pub struct A;

#[derive(TS)]
/// A doc comment.
#[ts(rename_all = "camelCase")]
pub(crate) enum B {
    C,
}
#[derive(TSX)]
struct NotTsx;
#[derive(MyTS, serde::Serialize)]
struct NotMine;
// #[derive(TS)]
struct Commented;
const Q: &str = "#[derive(TS)]";
struct Quoted;
#[derive(TS)]
const NOT_A_TYPE: u8 = 0;
struct After;
#[derive(
    Clone,
    TS,
)]
#[derive(Debug)]
struct D<T>(T);
"##;
    assert_eq!(
        derived_ts_types(src),
        [("A".into(), 1), ("B".into(), 4), ("D".into(), 21)]
    );
}

#[test_id(tw20h23)]
#[test]
fn the_listed_types_are_the_last_segment_of_each_export_all_path() {
    let src = "macro_rules! export_all {\n    ($($t:ty),+ $(,)?) => {};\n}\n\
               // export_all!(crate::x::Commented);\n\
               fn t() {\n    export_all!(\n        crate::a::B,\n        crate::c::d::E,\n    );\n}\n";
    assert_eq!(listed_types(src), ["B", "E"]);
}

#[test_id(te9g7zw)]
#[test]
fn every_ts_type_is_listed_in_its_crates_ts_bindings() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut derived = 0;
    let mut missing = Vec::new();
    for entry in std::fs::read_dir(&crates).expect("readable crates directory") {
        let dir = entry.expect("readable directory entry").path();
        let src_dir = dir.join("src");
        if !src_dir.is_dir() || dir.ends_with(VENDORED) {
            continue;
        }
        let name = dir.file_name().expect("crate directory name").display();
        let listed: HashSet<String> = match std::fs::read_to_string(src_dir.join("ts_bindings.rs"))
        {
            Ok(src) => listed_types(&src).into_iter().collect(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => HashSet::new(),
            Err(e) => panic!("read {name}'s ts_bindings.rs: {e}"),
        };
        let mut files = Vec::new();
        rust_files(&src_dir, &mut files);
        for file in &files {
            let src = std::fs::read_to_string(file).expect("readable source file");
            let shown = file.strip_prefix(&crates).unwrap_or(file).display();
            for (ty, line) in derived_ts_types(&src) {
                derived += 1;
                if !listed.contains(&ty) {
                    missing.push(format!(
                        "crates/{shown}:{line} {ty}: list it in `export_all!` in \
                         `crates/{name}/src/ts_bindings.rs`"
                    ));
                }
            }
        }
    }
    missing.sort();
    assert!(derived > 0, "no TS derive under {}", crates.display());
    assert!(
        missing.is_empty(),
        "{} TS type(s) are not exported:\n{}",
        missing.len(),
        missing.join("\n")
    );
}

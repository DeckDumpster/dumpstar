//! A test with no `#[test_id]` has no id for a deny-list row to name, so it could never be
//! disabled. This refuses one by file and line, over every `.rs` file under `crates/`.
//!
//! It reads source, so it cannot see a test a derive generates. ts-rs's `#[ts(export)]` makes
//! one with no `#[test]` to stamp, so it is refused too: it could never be denied.
//!
//! `code_only` is not shared with `strip` in `dumpstar-lakehouse/tests/tenant_isolation.rs`:
//! that one is private to an integration target and reads no char or byte-string literal,
//! either of which can hold the quote that would hide every test after it.

use std::path::{Path, PathBuf};

/// The vendored macro is an unmodified upstream copy and holds no test of dumpstar's.
pub(crate) const VENDORED: &str = "spira-test-id";

/// `src` with comments and the contents of string and char literals blanked, newlines kept,
/// so that a `#[test]` quoted in a fixture or a doc comment is not read as an attribute.
pub(crate) fn code_only(src: &str) -> Vec<u8> {
    let s = src.as_bytes();
    let mut out = s.to_vec();
    let ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || !c.is_ascii();
    let mut i = 0;
    while i < s.len() {
        let rest = &s[i..];
        let end = if rest.starts_with(b"//") {
            i + rest.iter().position(|&c| c == b'\n').unwrap_or(rest.len())
        } else if rest.starts_with(b"/*") {
            let (mut depth, mut j) = (1, i + 2);
            while j < s.len() && depth > 0 {
                if s[j..].starts_with(b"/*") {
                    (depth, j) = (depth + 1, j + 2);
                } else if s[j..].starts_with(b"*/") {
                    (depth, j) = (depth - 1, j + 2);
                } else {
                    j += 1;
                }
            }
            j
        } else if let Some(end) = raw_string_end(s, i) {
            end
        } else if s[i] == b'"' {
            quoted_end(s, i, b'"')
        } else if s[i] == b'\'' && s.get(i + 1) == Some(&b'\\') {
            quoted_end(s, i, b'\'')
        } else if s[i] == b'\'' {
            // `'x'` is a char literal; `'a` with no closing quote after one char is a lifetime.
            match src.get(i + 1..).and_then(|t| t.chars().next()) {
                Some(c) if s.get(i + 1 + c.len_utf8()) == Some(&b'\'') => i + 2 + c.len_utf8(),
                _ => {
                    i += 1;
                    continue;
                }
            }
        } else {
            // A whole word at once, so the `r` ending an identifier never opens a raw string.
            let word = rest.iter().take_while(|&&c| ident(c)).count();
            let raw_prefix = matches!(&rest[..word], b"r" | b"br" | b"cr");
            i += if raw_prefix || word == 0 { 1 } else { word };
            continue;
        };
        for b in &mut out[i..end.min(s.len())] {
            if *b != b'\n' {
                *b = b' ';
            }
        }
        i = end;
    }
    out
}

/// The end of the raw string whose `r` is at `i`, if one opens there.
fn raw_string_end(s: &[u8], i: usize) -> Option<usize> {
    if s[i] != b'r' {
        return None;
    }
    let hashes = s[i + 1..].iter().take_while(|&&c| c == b'#').count();
    let open = i + 1 + hashes;
    if s.get(open) != Some(&b'"') {
        return None;
    }
    let mut close = vec![b'"'];
    close.resize(1 + hashes, b'#');
    let body = &s[open + 1..];
    let at = body.windows(close.len()).position(|w| w == close);
    Some(at.map_or(s.len(), |at| open + 1 + at + close.len()))
}

/// The index just past the unescaped `quote` that closes the one at `open`.
fn quoted_end(s: &[u8], open: usize, quote: u8) -> usize {
    let mut j = open + 1;
    while j < s.len() {
        match s[j] {
            b'\\' => j += 2,
            c if c == quote => return j + 1,
            _ => j += 1,
        }
    }
    s.len()
}

/// One outer attribute of `code_only` source: where its `#` is, the index just past its `]`,
/// and its text between the brackets (closing one included) with whitespace removed.
pub(crate) struct Attribute {
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) text: String,
}

pub(crate) fn attributes(code: &[u8]) -> Vec<Attribute> {
    let mut found = Vec::new();
    let mut i = 0;
    while i < code.len() {
        if code[i] != b'#' {
            i += 1;
            continue;
        }
        let open = skip_ws(code, i + 1);
        if code.get(open) != Some(&b'[') {
            i += 1;
            continue;
        }
        let mut depth = 0;
        let mut end = open;
        while end < code.len() {
            match code[end] {
                b'[' => depth += 1,
                b']' => depth -= 1,
                _ => {}
            }
            end += 1;
            if depth == 0 {
                break;
            }
        }
        let text = code[open + 1..end]
            .iter()
            .filter(|c| !c.is_ascii_whitespace())
            .map(|&c| c as char)
            .collect();
        found.push(Attribute {
            start: i,
            end,
            text,
        });
        i = end;
    }
    found
}

pub(crate) fn skip_ws(code: &[u8], mut i: usize) -> usize {
    while code.get(i).is_some_and(u8::is_ascii_whitespace) {
        i += 1;
    }
    i
}

pub(crate) fn line_of(code: &[u8], at: usize) -> usize {
    1 + code[..at].iter().filter(|&&c| c == b'\n').count()
}

/// The 1-based line of each `#[test]` or `#[tokio::test]` with no `#[test_id(` among the
/// attributes before it. (One after it would reach the compiler too late to wrap the test.)
fn unstamped_lines(src: &str) -> Vec<usize> {
    let code = code_only(src);
    let mut found = Vec::new();
    let mut stamped = false;
    // Where the attribute run being read would continue.
    let mut run_end = 0;
    for Attribute { start, end, text } in attributes(&code) {
        if skip_ws(&code, run_end) != start {
            stamped = false;
        }
        let attr = text.strip_prefix("spira_test_id::").unwrap_or(&text);
        if attr.starts_with("test_id(") {
            stamped = true;
        }
        let is_test = ["test", "tokio::test"].iter().any(|name| {
            attr.strip_prefix(name)
                .is_some_and(|tail| tail.starts_with(']') || tail.starts_with('('))
        });
        if is_test && !stamped {
            found.push(line_of(&code, start));
        }
        run_end = end;
    }
    found
}

/// The 1-based line of each `#[ts(...)]` attribute that has `export` itself as an argument.
fn export_derive_lines(src: &str) -> Vec<usize> {
    let code = code_only(src);
    attributes(&code)
        .into_iter()
        .filter(|a| {
            a.text
                .strip_prefix("ts(")
                .and_then(|rest| rest.strip_suffix(")]"))
                .is_some_and(|args| args.split(',').any(|arg| arg == "export"))
        })
        .map(|a| line_of(&code, a.start))
        .collect()
}

pub(crate) fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("readable source directory") {
        let path = entry.expect("readable directory entry").path();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if path.is_dir() {
            if name != "target" && name != VENDORED {
                rust_files(&path, out);
            }
        } else if name.ends_with(".rs") {
            out.push(path);
        }
    }
}

#[test_id(t8396oo)]
#[test]
fn every_test_carries_an_id() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    rust_files(&crates, &mut files);
    files.sort();
    assert!(!files.is_empty(), "no source under {}", crates.display());
    let mut missing = Vec::new();
    for file in &files {
        let src = std::fs::read_to_string(file).expect("readable source file");
        let shown = file.strip_prefix(&crates).unwrap_or(file).display();
        for line in unstamped_lines(&src)
            .into_iter()
            .chain(export_derive_lines(&src))
        {
            missing.push(format!("crates/{shown}:{line}"));
        }
    }
    assert!(
        missing.is_empty(),
        "{} test(s) carry no #[test_id]; run `test-registry stamp --path <file>`:\n{}\n\
         `#[ts(export)]` generates a test no id can be stamped on; call `export_all()` for the \
         type in its crate's `src/ts_bindings.rs` instead",
        missing.len(),
        missing.join("\n")
    );
}

#[test_id(tno3ouq)]
#[test]
fn a_test_is_unstamped_unless_an_id_precedes_its_test_attribute() {
    let src = "#[test_id(t000000)]\n#[test]\nfn a() {}\n\
               \x20   #[test]\n    fn b() {}\n\
               #[tokio::test(flavor = \"multi_thread\")]\nasync fn c() {}\n\
               #[test_id(t000001)]\n// why\n#[allow(unused)]\n#[tokio::test]\nasync fn d() {}\n\
               #[test]\n#[test_id(t000002)]\nfn e() {}\n\
               #[cfg(test)]\nmod m {}\n";
    assert_eq!(unstamped_lines(src), [4, 6, 13]);
}

#[test_id(t9rgqh2)]
#[test]
fn a_ts_export_derive_is_found_only_as_a_bare_export_argument() {
    let src = "#[ts(export)]\nstruct A;\n\
               #[derive(TS)]\n#[ts(export, rename_all = \"camelCase\")]\nstruct B;\n\
               #[ts(rename = \"export\")]\nstruct C;\n\
               #[ts(export_to = \"x/\")]\nstruct D;\n\
               // #[ts(export)]\n/* #[ts(export)] */\n\
               const E: &str = \"#[ts(export)]\";\n";
    assert_eq!(export_derive_lines(src), [1, 4]);
}

#[test_id(tzy9y2v)]
#[test]
fn a_test_attribute_quoted_in_a_comment_or_literal_is_not_a_test() {
    let quoted = r###"
// #[test]
/* outer /* #[test] */ #[test] */
const A: &str = "\"
#[test]";
const B: &str = r#"" #[test] "#;
const C: &[u8] = br"#[test]";
fn f<'a>(x: &'a str) -> (char, char, char) { ('"', '\'', 'é') }
"###;
    assert!(unstamped_lines(quoted).is_empty());
    let after = format!("{quoted}#[test]\nfn real() {{}}\n");
    assert_eq!(unstamped_lines(&after).len(), 1, "a real one is still seen");
}

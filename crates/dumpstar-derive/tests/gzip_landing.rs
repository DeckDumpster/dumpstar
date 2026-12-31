//! The nightly fetch asks for gzip, and what lands in `raw/` is the same whether
//! the upstream sent it or not: the decompressed bytes and their manifest.

#[macro_use]
extern crate spira_test_id;

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;

use dumpstar_derive::{CARDS, OFFICIAL, WireFetch};
use dumpstar_ingest::landing::Wire;
use dumpstar_swu::fetch::Fetch;
use dumpster_kit_lake::{DirStore, Manifest, RawLanding, keys, sink::sha256_hex};
use flate2::{Compression, write::GzEncoder};

const DATE: &str = "2026-08-11";

#[test_id(t31atwn)]
#[test]
fn a_gzipped_answer_lands_as_a_plain_one_does() {
    let page = format!("{{\"data\":[\"{}\"]}}", "Luke Skywalker ".repeat(500)).into_bytes();
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(&page).unwrap();
    let gzipped = enc.finish().unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let answers = [(page.clone(), ""), (gzipped, "Content-Encoding: gzip\r\n")];
    let server = std::thread::spawn(move || {
        answers.map(|(body, encoding)| {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).unwrap();
            write!(
                s,
                "HTTP/1.1 200 OK\r\n{encoding}Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .unwrap();
            s.write_all(&body).unwrap();
            String::from_utf8_lossy(&buf[..n]).to_lowercase()
        })
    });

    let dir = tempfile::tempdir().unwrap();
    let landing = Arc::new(RawLanding::new(
        Box::new(DirStore::new(dir.path())),
        DATE,
        "2026-08-11T04:51:02Z",
    ));
    let fetch = WireFetch::new(Wire::default().landing_in(Arc::clone(&landing))).unwrap();
    for n in 1..=2 {
        let got = fetch.get(&format!("{base}/api/cards?page={n}")).unwrap();
        assert_eq!(got, page);
    }
    for request in server.join().unwrap() {
        assert!(request.contains("accept-encoding: gzip"), "{request}");
    }
    landing.finalize(None).unwrap();

    let key = keys::manifest_key(OFFICIAL, CARDS, DATE, landing.run_id());
    let manifest: Manifest =
        serde_json::from_slice(&std::fs::read(dir.path().join(key)).unwrap()).unwrap();
    assert_eq!(manifest.parts.len(), 2);
    for part in &manifest.parts {
        assert_eq!(part.bytes, page.len() as u64);
        assert_eq!(part.sha256, sha256_hex(&page));
        let stored = std::fs::read(dir.path().join(&part.key)).unwrap();
        assert_eq!(zstd::decode_all(&stored[..]).unwrap(), page);
    }
}

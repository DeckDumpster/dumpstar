//! The commit-status step of `.github/workflows/ci.yml` (sp-msc9xk): its `run:` script, read
//! from the workflow file, run by bash and curl against a local stand-in for the GitHub API.
//!
//! This spawns `bash` and `curl`, the exception to law-a-unit-test-calls-no-binary: the unit
//! under test is a shell script embedded in YAML whose whole behaviour is what curl's exit
//! code and the HTTP status do to its loops, so the test has to run it. The stand-in is an
//! in-process TcpListener; nothing leaves the machine.

#[macro_use]
extern crate spira_test_id;

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The step's script as it stands in ci.yml, with the two `${{ }}` expressions the Actions
/// runner would have substituted filled in.
fn step_script() -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.github/workflows/ci.yml");
    let yml = std::fs::read_to_string(path).unwrap();
    let from = yml
        .find("- name: Report result as commit statuses")
        .expect("the status step exists");
    let rest = &yml[from..];
    let run = rest
        .find("        run: |\n")
        .expect("the step has a run block");
    let mut script = String::new();
    for line in rest[run..].lines().skip(1) {
        match line.strip_prefix("          ") {
            Some(l) => script.push_str(l),
            None if line.trim().is_empty() => {}
            None => break,
        }
        script.push('\n');
    }
    script
        .replace("${{ github.repository }}", "o/r")
        .replace("${{ github.event_name }}", "pull_request")
}

/// (context, status answered) per request, in arrival order; bodies kept for the shape check.
type Seen = Arc<Mutex<Vec<(String, u16, String)>>>;

/// Answers each POST with `answer(n)` (0: never answers), n counting from 0 over all requests.
fn stand_in(answer: impl Fn(usize) -> u16 + Send + 'static) -> (String, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen: Seen = Arc::default();
    let log = seen.clone();
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for (n, conn) in listener.incoming().enumerate() {
            let Ok(mut conn) = conn else { continue };
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let (head_end, len) = loop {
                let Ok(k) = conn.read(&mut chunk) else {
                    break (0, 0);
                };
                if k == 0 {
                    break (0, 0);
                }
                buf.extend_from_slice(&chunk[..k]);
                if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&buf[..i]).to_lowercase();
                    let len = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .map_or(0, |v| v.trim().parse().unwrap());
                    break (i + 4, len);
                }
            };
            while head_end > 0 && buf.len() < head_end + len {
                let k = conn.read(&mut chunk).unwrap_or(0);
                if k == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..k]);
            }
            let request_line = String::from_utf8_lossy(&buf)
                .lines()
                .next()
                .unwrap_or("")
                .to_string();
            let body = String::from_utf8_lossy(buf.get(head_end..).unwrap_or(&[])).to_string();
            let code = answer(n);
            let context = body
                .split("\"context\":\"")
                .nth(1)
                .and_then(|s| s.split('"').next())
                .unwrap_or("?")
                .to_string();
            log.lock()
                .unwrap()
                .push((context, code, format!("{request_line} {body}")));
            if code == 0 {
                // No answer: keep the connection open so curl's --max-time is what ends it.
                held.push(conn);
                continue;
            }
            let _ = write!(
                conn,
                "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            );
        }
    });
    (url, seen)
}

struct Ran {
    code: Option<i32>,
    seen: Vec<(String, u16, String)>,
    took: Duration,
}

fn run(answer: impl Fn(usize) -> u16 + Send + 'static) -> Ran {
    let (url, seen) = stand_in(answer);
    let t = Instant::now();
    let out = Command::new("bash")
        .args(["-e", "-c", &step_script()])
        .env("GITHUB_API_URL", &url)
        .env("GH_TOKEN", "t")
        .env("SHA", "abc123")
        .env("STATE", "success")
        .env("RUN_URL", "https://example.test/run/1")
        .output()
        .unwrap();
    let took = t.elapsed();
    let seen = seen.lock().unwrap().clone();
    Ran {
        code: out.status.code(),
        seen,
        took,
    }
}

fn successes(r: &Ran, context: &str) -> usize {
    r.seen
        .iter()
        .filter(|(c, code, _)| c == context && *code / 100 == 2)
        .count()
}

#[test_id(tyyeomd)]
#[test]
fn a_502_on_the_first_post_is_posted_again_and_both_contexts_land() {
    let r = run(|n| if n == 0 { 502 } else { 201 });
    assert_eq!(r.code, Some(0), "step must exit 0; saw {:?}", r.seen);
    assert_eq!(successes(&r, "gate"), 1);
    assert_eq!(successes(&r, "test"), 1);
}

#[test_id(tjr3q8a)]
#[test]
fn a_non_transient_error_is_not_retried_and_fails_the_step() {
    for status in [403u16, 422, 501] {
        let r = run(move |_| status);
        assert_ne!(r.code, Some(0), "{status}");
        assert_eq!(
            r.seen.iter().filter(|(c, ..)| c == "gate").count(),
            1,
            "{status}: {:?}",
            r.seen
        );
    }
}

#[test_id(tan6k3g)]
#[test]
fn a_post_that_times_out_is_posted_again() {
    let r = run(|n| if n == 0 { 0 } else { 201 });
    assert_eq!(r.code, Some(0), "{:?}", r.seen);
    assert_eq!(successes(&r, "gate"), 1);
    assert_eq!(successes(&r, "test"), 1);
    assert!(r.took < Duration::from_secs(30), "took {:?}", r.took);
}

#[test_id(t0nok6i)]
#[test]
fn a_503_on_every_post_fails_the_step_after_a_bounded_number_of_attempts() {
    let r = run(|_| 503);
    assert_ne!(r.code, Some(0));
    assert!(r.took < Duration::from_secs(30), "took {:?}", r.took);
    for context in ["gate", "test"] {
        let n = r.seen.iter().filter(|(c, ..)| c == context).count();
        assert_eq!(n, 3, "{context} attempts: {:?}", r.seen);
    }
}

#[test_id(tu1dykj)]
#[test]
fn a_201_makes_one_post_per_context_with_the_status_fields() {
    let r = run(|_| 201);
    assert_eq!(r.code, Some(0));
    assert_eq!(r.seen.len(), 2, "{:?}", r.seen);
    for (ctx, _, raw) in &r.seen {
        assert!(raw.starts_with("POST /repos/o/r/statuses/abc123 "), "{raw}");
        for want in [
            "\"state\":\"success\"".to_string(),
            format!("\"context\":\"{ctx}\""),
            "\"target_url\":\"https://example.test/run/1\"".into(),
            "\"description\":\"deploy/ci.sh (pull_request)\"".into(),
        ] {
            assert!(raw.contains(&want), "{want} missing from {raw}");
        }
    }
}

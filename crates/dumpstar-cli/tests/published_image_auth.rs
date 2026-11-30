//! `deploy/published-image-lib.sh` never leaves a ghcr login in the shared
//! per-user `auth.json`, and its pull ignores one another job left there
//! (sp-wuz4ng). The code under test is a shell script, so this spawns bash: a
//! justified exception to law-a-unit-test-calls-no-binary. The library names
//! the image with `git rev-parse` on a real tree, so each test makes a
//! throwaway repository with real `git`. `podman` is a stub that logs its argv
//! and `$REGISTRY_AUTH_FILE`, so no registry or container store is touched.

#[macro_use]
extern crate spira_test_id;

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};

use tempfile::TempDir;

const STALE: &str = r#"{"auths":{"ghcr.io":{"auth":"c3RhbGU="}}}"#;

/// Like the registry, a pull that presents any ghcr login is refused: the stale
/// one has expired, and the package needs none. `$STUB_FAIL` fails one verb;
/// during `push`, `$STUB_SIGNAL` is sent to the shell that called it.
const PODMAN: &str = r#"#!/bin/sh
echo "$*|${REGISTRY_AUTH_FILE:-}" >>"$STUB_LOG"
[ "$1" = "${STUB_FAIL:-}" ] && exit 1
auth="${REGISTRY_AUTH_FILE:-$XDG_RUNTIME_DIR/containers/auth.json}"
case "$1" in
login) cat >/dev/null; echo '{"auths":{"ghcr.io":{"auth":"am9i"}}}' >"$auth" ;;
pull)
	if grep -q ghcr.io "$auth"; then
		echo 'invalid status code from registry 403 (Forbidden)' >&2
		exit 125
	fi ;;
image) [ "$2" = exists ] && exit 1; echo abcdef0123456789 ;;
push) if [ -n "${STUB_SIGNAL:-}" ]; then kill -s "$STUB_SIGNAL" "$PPID"; fi ;;
esac
exit 0
"#;

struct Host {
    dir: TempDir,
}

impl Host {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        for sub in ["home", "run/containers", "bin", "tmp", "repo"] {
            std::fs::create_dir_all(dir.path().join(sub)).unwrap();
        }
        let stub = dir.path().join("bin/podman");
        std::fs::write(&stub, PODMAN).unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let host = Self { dir };
        std::fs::write(host.shared_auth(), STALE).unwrap();
        for args in [
            &["init", "-q"][..],
            &["commit", "-q", "--allow-empty", "-m", "x"][..],
        ] {
            let out = host.git(args);
            assert!(out.status.success(), "git {args:?}: {out:?}");
        }
        host
    }

    fn path(&self, sub: &str) -> PathBuf {
        self.dir.path().join(sub)
    }

    fn shared_auth(&self) -> PathBuf {
        self.path("run/containers/auth.json")
    }

    fn git(&self, args: &[&str]) -> Output {
        Command::new("git")
            .arg("-C")
            .arg(self.path("repo"))
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .env("HOME", self.path("home"))
            .output()
            .expect("git runs")
    }

    fn tree_ref(&self) -> String {
        let out = self.git(&["rev-parse", "HEAD^{tree}"]);
        let tree = String::from_utf8(out.stdout).unwrap();
        format!("ghcr.io/deckdumpster/dumpstar-image:tree-{}", tree.trim())
    }

    /// Sources the library and calls `function`, with a job token set unless
    /// `env` overrides it.
    fn call(&self, function: &[&str], env: &[(&str, &str)]) -> Output {
        let lib =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../deploy/published-image-lib.sh");
        let path = format!(
            "{}:{}",
            self.path("bin").display(),
            std::env::var("PATH").unwrap()
        );
        Command::new("bash")
            .args(["-c", r#"set -euo pipefail; . "$1"; shift; "$@""#, "bash"])
            .arg(lib)
            .args(function)
            .env_clear()
            .env("PATH", path)
            .env("HOME", self.path("home"))
            .env("XDG_RUNTIME_DIR", self.path("run"))
            .env("TMPDIR", self.path("tmp"))
            .env("DUMPSTAR_DEPLOY_IMAGE", "pull")
            .env("GHCR_TOKEN", "job-token")
            .env("STUB_LOG", self.path("stub.log"))
            .envs(env.iter().copied())
            .output()
            .expect("bash runs")
    }

    fn fetch(&self, fail: &str) -> Output {
        let repo = self.path("repo");
        self.call(
            &["dumpstar_image_fetch", repo.to_str().unwrap()],
            &[("STUB_FAIL", fail)],
        )
    }

    fn publish(&self, env: &[(&str, &str)]) -> Output {
        let repo = self.path("repo");
        self.call(
            &[
                "dumpstar_image_publish",
                "local:img",
                repo.to_str().unwrap(),
            ],
            env,
        )
    }

    /// The `$REGISTRY_AUTH_FILE` of the one stub call whose argv starts with `verb`.
    fn auth_file_of(&self, verb: &str) -> String {
        let log = std::fs::read_to_string(self.path("stub.log")).unwrap();
        let calls: Vec<&str> = log.lines().filter(|l| l.starts_with(verb)).collect();
        assert_eq!(calls.len(), 1, "want one `{verb}` call:\n{log}");
        calls[0].rsplit_once('|').unwrap().1.to_string()
    }

    fn assert_left_nothing_behind(&self) {
        assert_eq!(
            std::fs::read_to_string(self.shared_auth()).unwrap(),
            STALE,
            "the shared auth file changed"
        );
        let left: Vec<_> = std::fs::read_dir(self.path("tmp"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert!(left.is_empty(), "left in TMPDIR: {left:?}");
    }
}

#[test_id(tchl74p)]
#[test]
fn fetch_pulls_despite_a_stale_login_in_the_shared_auth_file() {
    let host = Host::new();
    let out = host.fetch("");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("{}\n", host.tree_ref()),
        "{out:?}"
    );
}

#[test_id(t3g3zwq)]
#[test]
fn fetch_leaves_the_shared_auth_file_and_tmpdir_as_it_found_them() {
    for fail in ["", "pull"] {
        let host = Host::new();
        let out = host.fetch(fail);
        assert_eq!(out.status.success(), fail.is_empty(), "{out:?}");
        host.assert_left_nothing_behind();
    }
}

#[test_id(thy7m1f)]
#[test]
fn publish_leaves_the_shared_auth_file_and_tmpdir_as_it_found_them() {
    for fail in ["", "login", "push"] {
        let host = Host::new();
        let out = host.publish(&[("STUB_FAIL", fail)]);
        assert_eq!(out.status.success(), fail.is_empty(), "{fail}: {out:?}");
        host.assert_left_nothing_behind();
    }
}

#[test_id(thqs0of)]
#[test]
fn publish_logs_in_and_pushes_with_one_private_auth_file() {
    let host = Host::new();
    let out = host.publish(&[]);
    assert!(out.status.success(), "{out:?}");
    let login = host.auth_file_of("login ");
    assert!(!login.is_empty(), "login used the default auth file");
    assert_ne!(PathBuf::from(&login), host.shared_auth());
    assert_eq!(host.auth_file_of("push "), login);
}

#[test_id(trkzkvn)]
#[test]
fn an_interrupted_publish_removes_its_private_auth_file() {
    for signal in ["TERM", "INT"] {
        let host = Host::new();
        let out = host.publish(&[("STUB_SIGNAL", signal)]);
        assert!(!out.status.success(), "{signal}: {out:?}");
        assert!(!host.auth_file_of("login ").is_empty());
        host.assert_left_nothing_behind();
    }
}

/// `deploy/env.sh` publishes from an operator's machine on their own login.
#[test_id(t0zni1m)]
#[test]
fn publish_without_a_token_pushes_on_the_operators_own_login() {
    let host = Host::new();
    let out = host.publish(&[("GHCR_TOKEN", "")]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        host.auth_file_of("push "),
        "",
        "push left the default login"
    );
    let log = std::fs::read_to_string(host.path("stub.log")).unwrap();
    assert!(!log.contains("login "), "{log}");
    host.assert_left_nothing_behind();
}

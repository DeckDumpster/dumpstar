//! The shared Rust compile cache wiring (sp-2i16qf, sp-ma66i8, sp-p7xf0n,
//! sp-p7xf0n.1): hermetic, no cargo, no podman, no network.
//!
//! The behaviour tests spawn `bash` and `sh`, the exception to
//! law-a-unit-test-calls-no-binary: the unit under test is a shell script
//! (`deploy/rust-cache.sh`, `deploy/sccache-probe.sh`, `deploy/runner-deps.sh`,
//! `deploy/image-lib.sh`), so the test has to run it. `curl`, `nix`, `nix-store`,
//! `podman`, `id`, `sccache` and `rustc` are stubs where a case needs a particular
//! answer from them.

#[macro_use]
extern crate spira_test_id;

use std::fs;
use std::net::TcpListener;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tempfile::TempDir;

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(path: &str) -> String {
    fs::read_to_string(repo().join(path)).unwrap_or_else(|e| panic!("{path}: {e}"))
}

/// A file without its whole-line comments, so a commented-out use is no use.
fn code(path: &str) -> String {
    read(path)
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n")
}

/// A throwaway `HOME`, sccache directory and stub directory for one case.
struct Sandbox {
    dir: TempDir,
    // Under `cargo test` the cases share a process, and a child forked while a
    // stub is open for writing makes running that stub fail with ETXTBSY.
    _serial: MutexGuard<'static, ()>,
}

impl Sandbox {
    fn new() -> Self {
        static SERIAL: Mutex<()> = Mutex::new(());
        let serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        Sandbox {
            dir: tempfile::tempdir().unwrap(),
            _serial: serial,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn stub(&self, name: &str, body: &str) -> PathBuf {
        let path = self.path(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, body).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// A command in the repo root that sees nothing of the caller's cache
    /// settings: the rust tier runs this test with its own cache switched on.
    fn command(&self, program: &str) -> Command {
        let mut cmd = Command::new(program);
        cmd.current_dir(repo());
        for (key, _) in std::env::vars_os() {
            let name = key.to_string_lossy();
            if name == "RUSTC_WRAPPER"
                || name == "CARGO_INCREMENTAL"
                || name.starts_with("SCCACHE_")
                || name.starts_with("DUMPSTAR_")
                || name == "SHARED_SCCACHE_ENDPOINT"
                || name == "SUDO_USER"
            {
                cmd.env_remove(&key);
            }
        }
        // The machine's own daemon-installed Nix, if it has one, is out of
        // sight: a case that has one puts it under this directory.
        cmd.env("HOME", self.path("home"))
            .env("DUMPSTAR_SCCACHE_DIR", self.path("sccache-dir"))
            .env("DUMPSTAR_NIX_SYSTEM_PROFILE", self.path("nix-system"));
        cmd
    }

    /// Source `deploy/rust-cache.sh`, then run `call`.
    fn rust_cache(&self, call: &str, env: &[(&str, &str)]) -> String {
        self.run_rust_cache(call, env).1
    }

    /// As `rust_cache`, with the exit status of `call`.
    fn run_rust_cache(&self, call: &str, env: &[(&str, &str)]) -> (Option<i32>, String) {
        let out = self
            .command("bash")
            .args(["-c", &format!(". deploy/rust-cache.sh; {call}")])
            .envs(env.iter().copied())
            .output()
            .expect("bash runs");
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        (out.status.code(), text)
    }

    /// The probe wraps `rustc -vV`. A stub answers it: the rustup proxy, under
    /// this case's empty `HOME`, would download a toolchain.
    fn probe(&self, sccache: &Path) -> Output {
        self.stub("bin/rustc", "#!/bin/sh\n");
        self.command("sh")
            .arg("deploy/sccache-probe.sh")
            .arg(sccache)
            .env("PATH", self.stub_path())
            .output()
            .expect("sh runs")
    }

    /// The system tools, behind this case's stubs.
    fn stub_path(&self) -> String {
        format!("{}:/usr/bin:/bin", self.path("bin").display())
    }

    /// `runner-deps.sh` seeing only this case's stubs and the system tools.
    fn runner_deps(&self, mode: &str, env: &[(&str, &str)]) -> (Output, String) {
        let out = self
            .command("bash")
            .args(["deploy/runner-deps.sh", mode])
            .env("PATH", self.stub_path())
            .envs(env.iter().copied())
            .output()
            .expect("bash runs");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (out, text)
    }

    /// `bin/curl` appending every call to `curl.log`, then running `body`.
    fn recording_curl(&self, body: &str) {
        let log = self.path("curl.log");
        self.stub(
            "bin/curl",
            &format!("#!/bin/sh\necho \"$*\" >>'{}'\n{body}\n", log.display()),
        );
    }

    /// A `curl` that serves the Nix installer and its published checksum.
    fn nix_release(&self, installer: &Path, checksum: &Path) {
        self.recording_curl(&format!(
            r#"while [ $# -gt 0 ]; do
    case "$1" in
        -o) out=$2; shift ;;
        http*) url=$1 ;;
    esac
    shift
done
case "$url" in
    */install.sha256) cp '{}' "$out" ;;
    */install) cp '{}' "$out" ;;
    *) exit 22 ;;
esac"#,
            checksum.display(),
            installer.display()
        ));
    }

    /// What was logged to `name`, empty when nothing was.
    fn log(&self, name: &str) -> String {
        fs::read_to_string(self.path(name)).unwrap_or_default()
    }

    /// A fake two-path store closure, read-only as the real store is, behind an
    /// out-link at `sccache-dir`, with a `nix-store` that lists it. Returns the
    /// sccache store path.
    fn fake_closure(&self) -> PathBuf {
        self.stub("fake/aaa-sccache/bin/sccache", "#!/bin/sh\n");
        self.stub("fake/bbb-libc/lib/libc.so", "");
        let root = fs::canonicalize(self.path("fake")).unwrap();
        let (sccache, libc) = (root.join("aaa-sccache"), root.join("bbb-libc"));
        self.chmod_fake("a-w");
        symlink(&sccache, self.path("sccache-dir")).unwrap();
        self.stub(
            "bin/nix-store",
            &format!(
                "#!/bin/sh\n[ \"$*\" = '--query --requisites {0}' ] || exit 1\n\
                 printf '%s\\n' '{0}' '{1}'\n",
                sccache.display(),
                libc.display()
            ),
        );
        sccache
    }

    /// Run `dumpstar_image_ensure` in its own process group, send the group
    /// `signal` once a stub has touched `marker`, and return what `TMPDIR` then
    /// holds.
    fn interrupt_image_ensure(&self, signal: &str) -> Vec<std::ffi::OsString> {
        let tmp = self.path("ctx-tmp");
        fs::create_dir(&tmp).unwrap();
        // A shell cannot trap a signal it inherited as ignored, as a
        // background job inherits INT.
        let mut child = self
            .command("env")
            .args([
                "--default-signal=INT",
                "bash",
                "-c",
                ". deploy/rust-cache.sh; . deploy/image-lib.sh; DUMPSTAR_RUST_CACHE_STATE=on; \
                 dumpstar_image_ensure probe:x \"$PWD\"",
            ])
            .env("SCCACHE_WEBDAV_ENDPOINT", "http://store.invalid")
            .env("TMPDIR", &tmp)
            .env("PATH", self.stub_path())
            .process_group(0)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("bash runs");
        let marker = self.path("marker");
        while !marker.exists() {
            if child.try_wait().unwrap().is_some() {
                let out = child.wait_with_output().unwrap();
                panic!("exited before the marker: {out:?}");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        // bash's builtin: the tier's image ships no procps.
        let status = Command::new("bash")
            .args(["-c", "kill -\"$1\" -- \"$2\"", "kill", signal])
            .arg(format!("-{}", child.id()))
            .status()
            .expect("kill runs");
        assert!(status.success());
        // The outer shell can die before the subshell has cleaned up. The pipes
        // reach EOF only once every process holding them has exited.
        child.wait_with_output().unwrap();
        self.chmod_fake("u+w");
        fs::read_dir(&tmp)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect()
    }

    /// A stub body that touches `marker`, then stays busy until signalled.
    fn mark_and_hang(&self) -> String {
        format!("touch '{}'\nsleep 5", self.path("marker").display())
    }

    fn chmod_fake(&self, mode: &str) {
        let status = Command::new("/bin/chmod")
            .args(["-R", mode])
            .arg(self.path("fake"))
            .status()
            .expect("chmod runs");
        assert!(status.success());
    }
}

/// A `nix` whose `build` leaves `bin/sccache` at the out-link.
const WORKING_NIX: &str = r#"#!/bin/sh
echo "$*" >>"$(dirname "$HOME")/nix.log"
ls -A >"$(dirname "$HOME")/nix.cwd"
while [ $# -gt 0 ]; do
    if [ "$1" = --out-link ]; then
        mkdir -p "$2/bin" && printf '#!/bin/sh\n' >"$2/bin/sccache" && chmod +x "$2/bin/sccache"
        exit
    fi
    shift
done
exit 2
"#;

fn is_executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
}

#[test_id(t3uu0t9)]
#[test]
fn disabled_cache_says_so() {
    let out = Sandbox::new().rust_cache(
        "dumpstar_rust_cache_enable",
        &[("DUMPSTAR_RUST_CACHE", "off")],
    );
    assert!(out.contains("disabled (DUMPSTAR_RUST_CACHE=off)"), "{out}");
    assert!(out.contains("compiling cold"), "{out}");
}

#[test_id(terb4x1)]
#[test]
fn missing_sccache_says_so() {
    let out = Sandbox::new().rust_cache("dumpstar_rust_cache_enable", &[("PATH", "/usr/bin:/bin")]);
    assert!(out.contains("not installed"), "{out}");
    assert!(out.contains("compiling cold"), "{out}");
}

#[test_id(tqfmme5)]
#[test]
fn unreachable_store_falls_back_says_so() {
    let sandbox = Sandbox::new();
    // An installed sccache, so the case reaches the store on every machine.
    sandbox.stub("sccache-dir/bin/sccache", "#!/bin/sh\n");
    let (status, out) = sandbox.run_rust_cache(
        "dumpstar_rust_cache_enable",
        &[
            ("DUMPSTAR_RUST_CACHE", "on"),
            ("SHARED_SCCACHE_ENDPOINT", "http://127.0.0.1:1"),
        ],
    );
    assert_eq!(status, Some(0), "{out}");
    assert!(out.contains("unreachable"), "{out}");
    assert!(out.contains("compiling cold"), "{out}");
}

#[test_id(to6sfkc)]
#[test]
fn required_cache_unreachable_store_fails_and_names_the_endpoint() {
    let sandbox = Sandbox::new();
    sandbox.stub("sccache-dir/bin/sccache", "#!/bin/sh\n");
    let (status, out) = sandbox.run_rust_cache(
        "dumpstar_rust_cache_enable",
        &[
            ("DUMPSTAR_RUST_CACHE", "required"),
            ("SHARED_SCCACHE_ENDPOINT", "http://127.0.0.1:1"),
        ],
    );
    assert_eq!(status, Some(1), "{out}");
    assert!(out.contains("http://127.0.0.1:1 unreachable"), "{out}");
}

/// Unset, and empty: what GitHub passes for a variable that does not exist.
#[test_id(t7qekoj)]
#[test]
fn no_endpoint_compiles_cold_or_fails_when_required() {
    let sandbox = Sandbox::new();
    sandbox.stub("sccache-dir/bin/sccache", "#!/bin/sh\n");
    for env in [&[][..], &[("SHARED_SCCACHE_ENDPOINT", "")][..]] {
        for (mode, want) in [("on", 0), ("required", 1)] {
            let env = [env, &[("DUMPSTAR_RUST_CACHE", mode)]].concat();
            let (status, out) = sandbox.run_rust_cache("dumpstar_rust_cache_enable", &env);
            assert_eq!(status, Some(want), "{out}");
            let said = "==> rust cache: SHARED_SCCACHE_ENDPOINT is not set — compiling cold";
            assert_eq!(out.matches(said).count(), 1, "{out}");
        }
    }
}

#[test_id(t3atfdi)]
#[test]
fn required_cache_ignores_a_sccache_on_path() {
    let sandbox = Sandbox::new();
    sandbox.stub("bin/sccache", "#!/bin/sh\n");
    sandbox.stub("bin/curl", "#!/bin/sh\n");
    let (status, out) = sandbox.run_rust_cache(
        "dumpstar_rust_cache_enable",
        &[
            ("DUMPSTAR_RUST_CACHE", "required"),
            ("PATH", &sandbox.stub_path()),
        ],
    );
    assert_eq!(status, Some(1), "{out}");
    assert!(out.contains("not installed"), "{out}");
}

#[test_id(tzlr3gd)]
#[test]
fn image_build_context_carries_the_store_closure() {
    let sandbox = Sandbox::new();
    let sccache = sandbox.fake_closure();
    let dir = sandbox.path("ctx");
    fs::create_dir(&dir).unwrap();
    // Sourcing `rust-cache.sh` resets the state, so the call sets it.
    let (status, out) = sandbox.run_rust_cache(
        "DUMPSTAR_RUST_CACHE_STATE=on dumpstar_rust_cache_buildargs \"$CTX\"",
        &[
            ("SCCACHE_WEBDAV_ENDPOINT", "http://store.invalid"),
            ("CTX", dir.to_str().unwrap()),
            ("PATH", &sandbox.stub_path()),
        ],
    );
    sandbox.chmod_fake("u+w");
    assert_eq!(status, Some(0), "{out}");
    let context = out
        .lines()
        .find_map(|line| line.strip_prefix("sccache-bin="))
        .unwrap_or_else(|| panic!("no sccache-bin context: {out}"));
    assert_eq!(Path::new(context), dir, "{out}");
    let store = dir.join("store");
    assert!(
        is_executable(&store.join("aaa-sccache/bin/sccache")),
        "{out}"
    );
    assert!(store.join("bbb-libc/lib/libc.so").is_file(), "{out}");
    let build_arg = format!("SCCACHE_BIN={}/bin/sccache", sccache.display());
    assert!(out.lines().any(|line| line == build_arg), "{out}");
}

#[test_id(tqo458x)]
#[test]
fn image_build_context_is_removed_whether_the_build_passes_or_fails() {
    let sandbox = Sandbox::new();
    sandbox.fake_closure();
    // Exits 9 unless the context it is handed holds the closure.
    sandbox.stub(
        "bin/podman",
        r#"#!/bin/sh
[ "$1" = build ] || exit 0
for a; do
    case "$a" in sccache-bin=*) [ -d "${a#sccache-bin=}/store" ] && exit "$STUB_BUILD_RC" ;; esac
done
exit 9
"#,
    );
    let tmp = sandbox.path("ctx-tmp");
    for build_rc in [0, 1] {
        fs::create_dir_all(&tmp).unwrap();
        let (status, out) = sandbox.run_rust_cache(
            ". deploy/image-lib.sh; DUMPSTAR_RUST_CACHE_STATE=on; \
             dumpstar_image_ensure probe:x \"$PWD\" 2>&1",
            &[
                ("SCCACHE_WEBDAV_ENDPOINT", "http://store.invalid"),
                ("TMPDIR", tmp.to_str().unwrap()),
                ("PATH", &sandbox.stub_path()),
                ("STUB_BUILD_RC", &build_rc.to_string()),
            ],
        );
        assert_eq!(status, Some(build_rc), "{out}");
        let left: Vec<_> = fs::read_dir(&tmp).unwrap().collect();
        assert!(left.is_empty(), "build exiting {build_rc} left {left:?}");
    }
    sandbox.chmod_fake("u+w");
}

/// What a signal during `podman build` leaves in `TMPDIR`.
fn left_by_an_interrupted_build(signal: &str) -> Vec<std::ffi::OsString> {
    let sandbox = Sandbox::new();
    sandbox.fake_closure();
    sandbox.stub(
        "bin/podman",
        &format!(
            "#!/bin/sh\n[ \"$1\" = build ] || exit 0\n{}\n",
            sandbox.mark_and_hang()
        ),
    );
    sandbox.interrupt_image_ensure(signal)
}

#[test_id(tz5lkyl)]
#[test]
fn image_build_context_is_removed_when_the_build_is_interrupted() {
    let left = left_by_an_interrupted_build("TERM");
    assert!(left.is_empty(), "interrupted build left {left:?}");
}

#[test_id(tlpinrz)]
#[test]
fn image_build_context_is_removed_when_the_build_gets_int() {
    let left = left_by_an_interrupted_build("INT");
    assert!(left.is_empty(), "interrupted build left {left:?}");
}

#[test_id(t2u80o4)]
#[test]
fn image_build_context_is_removed_when_the_copy_is_interrupted() {
    let sandbox = Sandbox::new();
    sandbox.fake_closure();
    sandbox.stub("bin/podman", "#!/bin/sh\n");
    // The real copy runs first, so the half-built store is read-only.
    sandbox.stub(
        "bin/cp",
        &format!("#!/bin/sh\n/bin/cp \"$@\"\n{}\n", sandbox.mark_and_hang()),
    );
    // Root, as in the testenv rust tier, removes read-only trees. This `rm`
    // refuses them, as they refuse any other user.
    sandbox.stub(
        "bin/rm",
        r#"#!/bin/sh
for a; do
    [ -d "$a" ] && [ -n "$(find "$a" -type d ! -perm -u+w)" ] && exit 1
done
exec /bin/rm "$@"
"#,
    );
    let left = sandbox.interrupt_image_ensure("TERM");
    assert!(left.is_empty(), "interrupted copy left {left:?}");
}

#[test_id(tjt49xo)]
#[test]
fn image_ensure_keeps_the_callers_traps_and_returns_the_build_status() {
    let sandbox = Sandbox::new();
    sandbox.fake_closure();
    sandbox.stub("bin/podman", "#!/bin/sh\n[ \"$1\" != build ]\n");
    let tmp = sandbox.path("ctx-tmp");
    fs::create_dir(&tmp).unwrap();
    let (status, out) = sandbox.run_rust_cache(
        ". deploy/image-lib.sh; DUMPSTAR_RUST_CACHE_STATE=on; \
         trap 'echo caller-trap' EXIT; trap 'echo caller-term' TERM; trap 'echo caller-int' INT; \
         before=\"$(trap -p EXIT TERM INT)\"; \
         rc=0; dumpstar_image_ensure probe:x \"$PWD\" || rc=$?; \
         [ \"$(trap -p EXIT TERM INT)\" = \"$before\" ] && echo traps-kept; \
         echo returned; exit \"$rc\"",
        &[
            ("SCCACHE_WEBDAV_ENDPOINT", "http://store.invalid"),
            ("TMPDIR", tmp.to_str().unwrap()),
            ("PATH", &sandbox.stub_path()),
        ],
    );
    sandbox.chmod_fake("u+w");
    assert_eq!(status, Some(1), "{out}");
    assert!(
        out.ends_with("traps-kept\nreturned\ncaller-trap\n"),
        "{out}"
    );
}

#[test_id(tax11wq)]
#[test]
fn report_states_a_cold_run() {
    let out = Sandbox::new().rust_cache(
        "DUMPSTAR_RUST_CACHE_STATE=off dumpstar_rust_cache_report",
        &[],
    );
    assert!(out.contains("not in use"), "{out}");
}

#[test_id(tffb931)]
#[test]
fn ci_sh_and_image_lib_sh_use_the_cache() {
    assert!(code("deploy/ci.sh").contains("dumpstar_rust_cache_enable"));
    assert!(code("deploy/image-lib.sh").contains("dumpstar_rust_cache_buildargs"));
}

/// The lines of one TOML table: after its header, up to the next header.
fn table<'a>(toml: &'a str, header: &str) -> Vec<&'a str> {
    let mut lines = toml.lines().map(str::trim);
    assert!(lines.any(|line| line == header), "no {header} table");
    lines.take_while(|line| !line.starts_with('[')).collect()
}

/// Full DWARF made up most of each test executable, and the rust tier links
/// them all on every run, under a suite cap.
#[test_id(th3hcy2)]
#[test]
fn the_test_profile_keeps_only_line_tables() {
    let manifest = code("Cargo.toml");
    let dev = table(&manifest, "[profile.dev]");
    assert!(dev.contains(&r#"debug = "line-tables-only""#), "{dev:?}");
    let deps = table(&manifest, r#"[profile.dev.package."*"]"#);
    assert!(deps.contains(&"debug = false"), "{deps:?}");
}

#[test_id(th0boj0)]
#[test]
fn an_image_whose_closure_cannot_be_listed_is_not_built_cold_when_required() {
    let sandbox = Sandbox::new();
    sandbox.stub("bin/nix-store", "#!/bin/sh\nexit 1\n");
    let built = sandbox.path("built");
    sandbox.stub(
        "bin/podman",
        &format!(
            "#!/bin/sh\n[ \"$1\" = build ] && echo \"$*\" >'{}'\nexit 0\n",
            built.display()
        ),
    );
    let build = |mode: &str| {
        sandbox.run_rust_cache(
            ". deploy/image-lib.sh; DUMPSTAR_RUST_CACHE_STATE=on; \
             dumpstar_image_ensure probe:x \"$PWD\" 2>&1",
            &[
                ("DUMPSTAR_RUST_CACHE", mode),
                ("SCCACHE_WEBDAV_ENDPOINT", "http://store.invalid"),
                ("PATH", &sandbox.stub_path()),
            ],
        )
    };
    let (status, out) = build("required");
    assert_eq!(status, Some(1), "{out}");
    assert!(out.contains("nix-store cannot list the closure"), "{out}");
    assert!(!built.exists(), "built cold under required: {out}");

    let (status, out) = build("on");
    assert_eq!(status, Some(0), "{out}");
    assert!(out.contains("nix-store cannot list the closure"), "{out}");
    let args = sandbox.log("built");
    assert!(!args.contains("sccache-bin="), "{args}");
}

/// `PATH` after `ci.sh`'s `PATH` block, run on `inherited`.
fn ci_sh_path(sandbox: &Sandbox, inherited: &str) -> Vec<PathBuf> {
    let ci = code("deploy/ci.sh");
    let start = ci.find("for _nix_bin in").expect("a PATH block");
    let end = ci.find("\nexport PATH\n").expect("export PATH");
    let out = sandbox
        .command("bash")
        .args(["-c", &format!("{}\nprintf %s \"$PATH\"", &ci[start..end])])
        .env("PATH", inherited)
        .output()
        .expect("bash runs");
    let path = String::from_utf8(out.stdout).unwrap();
    path.split(':').map(PathBuf::from).collect()
}

#[test_id(tes7ix1)]
#[test]
fn ci_sh_finds_the_nix_profile_without_letting_it_shadow_the_toolchain() {
    let sandbox = Sandbox::new();
    let home = sandbox.path("home");
    let cargo = home.join(".cargo/bin");
    // A login shell, or a developer's, already has cargo on PATH.
    let with_cargo = format!("{}:/usr/bin:/bin", cargo.display());
    for inherited in ["/usr/bin:/bin", &with_cargo] {
        let dirs = ci_sh_path(&sandbox, inherited);
        let position = |dir: &Path| {
            dirs.iter()
                .position(|d| d == dir)
                .unwrap_or_else(|| panic!("no {dir:?} on PATH: {dirs:?}"))
        };
        let nix = position(&home.join(".nix-profile/bin"));
        for ahead in [&cargo, &home.join(".local/bin"), Path::new("/usr/bin")] {
            assert!(position(ahead) < nix, "{dirs:?}");
        }
        // A daemon install's nix-store: ci.sh is its own step on the runner
        // and inherits nothing from runner-deps.sh.
        let system = position(&sandbox.path("nix-system/bin"));
        assert!(position(Path::new("/usr/bin")) < system, "{dirs:?}");
    }
}

/// The Containerfile's builder step up to its `cargo build`, as the shell sees
/// it, then the wrapper it chose.
fn containerfile_cache_gate() -> String {
    let joined = code("Containerfile").replace("\\\n", " ");
    let start = joined.find("cache=off; why=;").expect("the cache gate");
    let end = start + joined[start..].find("&& cargo build").expect("cargo build");
    let probe = repo().join("deploy/sccache-probe.sh");
    format!(
        "{} && echo \"wrapper=$RUSTC_WRAPPER\"",
        joined[start..end].replace("/opt/sccache-probe.sh", probe.to_str().unwrap())
    )
}

#[test_id(tr37ymk)]
#[test]
fn containerfile_turns_the_wrapper_on_only_for_a_sccache_that_works() {
    let sandbox = Sandbox::new();
    sandbox.stub("bin/rustc", "#!/bin/sh\n");
    let working = sandbox.stub(
        "working",
        "#!/bin/sh\n[ \"$1\" = --version ] && exit 0\nexec \"$@\"\n",
    );
    let unrunnable = sandbox.stub("unrunnable", "#!/bin/sh\nexit 127\n");
    let dead = sandbox.stub(
        "dead",
        "#!/bin/sh\n[ \"$1\" = --version ] && exit 0\nexit 2\n",
    );
    let gate = containerfile_cache_gate();
    let run = |bin: &Path| {
        let out = sandbox
            .command("sh")
            .args(["-c", &gate])
            .env("PATH", sandbox.stub_path())
            .env("SCCACHE_WEBDAV_ENDPOINT", "http://store.invalid")
            .env("SCCACHE_BIN", bin)
            .output()
            .expect("sh runs");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    let out = run(&working);
    let wrapper = format!("wrapper={}\n", working.display());
    assert!(out.ends_with(&wrapper), "{out}");

    for (bin, why) in [
        (Path::new(""), "SCCACHE_BIN ('') names no executable"),
        (unrunnable.as_path(), "does not execute here"),
        (dead.as_path(), "did not start"),
    ] {
        let out = run(bin);
        assert!(out.contains(why), "{out}");
        assert!(out.ends_with("wrapper=\n"), "{out}");
    }
}

#[test_id(t61nr39)]
#[test]
fn ci_sh_stops_when_a_required_cache_is_unavailable() {
    let ci = code("deploy/ci.sh");
    for call in [
        "dumpstar_rust_cache_enable || exit 1",
        r#"dumpstar_rust_cache_report "clippy" || exit 1"#,
        r#"dumpstar_rust_cache_report "cargo test" || exit 1"#,
    ] {
        assert!(ci.lines().any(|line| line.trim() == call), "no `{call}`");
    }
}

#[test_id(txwtnif)]
#[test]
fn ci_sh_asks_for_the_cache_server_between_the_test_build_and_the_test_run() {
    let ci = code("deploy/ci.sh");
    let lines: Vec<_> = ci.lines().map(str::trim).collect();
    let after = |from: usize, what: &str, matches: &dyn Fn(&str) -> bool| {
        from + lines[from..]
            .iter()
            .position(|line| matches(line))
            .unwrap_or_else(|| panic!("no {what} from line {from} of ci.sh's code"))
    };
    let build = after(0, "`cargo nextest run --no-run`", &|line| {
        line.contains("cargo nextest run") && line.contains("--no-run")
    });
    let report = after(
        build + 1,
        "report that stops a failed build's run",
        &|line| line == r#"dumpstar_rust_cache_report "nextest build" || exit 1"#,
    );
    let run = after(0, "`cargo nextest run --no-fail-fast`", &|line| {
        line.contains("cargo nextest run") && line.contains("--no-fail-fast")
    });
    assert!(report < run, "the tests run before the report:\n{ci}");
}

#[test_id(tt9asf7)]
#[test]
fn ci_sh_reports_the_cache_and_stops_when_a_compile_fails() {
    let ci = code("deploy/ci.sh");
    for (step, label) in [("g_clippy", "clippy"), ("g_nextest", "nextest build")] {
        let start = ci.find(&format!("{step}() {{")).expect(step);
        let end = start + ci[start..].find("\n}\n").expect("the function's end") + 3;
        // The report passes, as under `on`: the failed compile alone must stop
        // the run.
        let script = format!(
            "set -euo pipefail; REPO_DIR=$PWD; tier() {{ :; }}; step() {{ :; }}\n\
             require_deny_list() {{ :; }}; deny_args() {{ _deny=(); }}\n\
             cargo() {{ case \"$*\" in 'nextest --version') ;; \
             clippy*|*--no-run*) return 101 ;; *) echo \"ran: $*\" ;; esac; }}\n\
             dumpstar_rust_cache_report() {{ echo \"report: $1\"; }}\n\
             {}{step}",
            &ci[start..end]
        );
        let out = Sandbox::new()
            .command("bash")
            .args(["-c", &script])
            .output()
            .expect("bash runs");
        assert_eq!(out.status.code(), Some(1), "{step}: {out:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(stdout, format!("report: {label}\n"), "{step}: {out:?}");
    }
}

/// A sccache whose server runs `server` in the foreground, as the real one does
/// under `SCCACHE_NO_DAEMON`, and whose stats show one hit. Every other call is
/// logged to `sccache.log`. Beside it, a `rustc` that logs its arguments to
/// `rustc.log` and puts the cargo-built guard at its `-o` path.
fn sccache_with_server(sandbox: &Sandbox, server: &str) {
    sandbox.stub("bin/curl", "#!/bin/sh\n");
    sandbox.stub(
        "sccache-dir/bin/sccache",
        &format!(
            "#!/bin/sh\nif [ \"$SCCACHE_START_SERVER\" = 1 ]; then {server}; fi\n\
             echo \"$*\" >>'{}'\n\
             [ \"$1\" = --show-stats ] && printf 'Cache hits 1\\nCache misses 0\\n'\nexit 0\n",
            sandbox.path("sccache.log").display()
        ),
    );
    sandbox.stub(
        "bin/rustc",
        &format!(
            "#!/bin/sh\necho \"$*\" >>'{}'\n\
             while [ $# -gt 0 ]; do [ \"$1\" = -o ] && exec cp '{}' \"$2\"; shift; done\nexit 2\n",
            sandbox.path("rustc.log").display(),
            env!("CARGO_BIN_EXE_sccache")
        ),
    );
}

const LIVE_SERVER: &str = "exec sleep 30";
const PORT_TAKEN: &str = "echo 'sccache: error: Address already in use (os error 98)' >&2; exit 2";

/// Run `call` against the stubbed sccache, with `port` as the server's.
fn run_with_server(sandbox: &Sandbox, mode: &str, port: u16, call: &str) -> (Option<i32>, String) {
    sandbox.run_rust_cache(
        call,
        &[
            ("DUMPSTAR_RUST_CACHE", mode),
            // Answered by the stub `curl`.
            ("SHARED_SCCACHE_ENDPOINT", "http://store.invalid"),
            // Too short to outlast a test execution: enable overrides it.
            ("SCCACHE_IDLE_TIMEOUT", "1"),
            ("DUMPSTAR_SCCACHE_SERVER_PORT", &port.to_string()),
            ("TMPDIR", sandbox.dir.path().to_str().unwrap()),
            ("PATH", &sandbox.stub_path()),
        ],
    )
}

/// A port nothing listens on, for a server that never comes up: an answering
/// one could be taken for it before its process had exited.
const SILENT_PORT: u16 = 1;

#[test_id(tadytop)]
#[test]
fn required_cache_fails_when_the_server_does_not_start() {
    let sandbox = Sandbox::new();
    sccache_with_server(&sandbox, PORT_TAKEN);
    let (status, out) = run_with_server(
        &sandbox,
        "required",
        SILENT_PORT,
        "dumpstar_rust_cache_enable",
    );
    assert_eq!(status, Some(1), "{out}");
    assert!(out.contains("did not start"), "{out}");
    assert!(out.contains("Address already in use"), "{out}");
}

#[test_id(tngs7mh)]
#[test]
fn a_server_that_does_not_start_compiles_cold_and_says_so() {
    let sandbox = Sandbox::new();
    sccache_with_server(&sandbox, PORT_TAKEN);
    let (status, out) = run_with_server(
        &sandbox,
        "on",
        SILENT_PORT,
        "dumpstar_rust_cache_enable && \
         echo \"STATE=$DUMPSTAR_RUST_CACHE_STATE WRAPPER=${RUSTC_WRAPPER-unset}\"",
    );
    assert_eq!(status, Some(0), "{out}");
    assert!(out.contains("did not start"), "{out}");
    assert!(out.contains("STATE=off WRAPPER=unset"), "{out}");
}

#[test_id(tmqfyx0)]
#[test]
fn required_cache_fails_when_the_server_dies_before_the_report() {
    let sandbox = Sandbox::new();
    sccache_with_server(&sandbox, LIVE_SERVER);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let (status, out) = run_with_server(
        &sandbox,
        "required",
        listener.local_addr().unwrap().port(),
        "dumpstar_rust_cache_enable && echo \"PID=$DUMPSTAR_SCCACHE_SERVER_PID\" && \
         kill \"$DUMPSTAR_SCCACHE_SERVER_PID\" && wait; dumpstar_rust_cache_report clippy",
    );
    assert_eq!(status, Some(1), "{out}");
    let pid = out
        .lines()
        .find_map(|line| line.strip_prefix("PID="))
        .unwrap_or_default();
    let lost = format!("sccache server (pid {pid}) exited since enable");
    assert!(out.contains(&lost), "{out}");
}

#[test_id(t3iz43w)]
#[test]
fn required_cache_refuses_the_next_compile_after_the_server_dies() {
    let sandbox = Sandbox::new();
    sccache_with_server(&sandbox, "echo 'server said: bye' >&2; exec sleep 30");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    // The port is this test's listener, so enable can return before the stub has run.
    let (status, out) = run_with_server(
        &sandbox,
        "required",
        listener.local_addr().unwrap().port(),
        "dumpstar_rust_cache_enable && echo \"PID=$DUMPSTAR_SCCACHE_SERVER_PID\" && \
         until [ -s \"$DUMPSTAR_SCCACHE_SERVER_LOG\" ] || \
         ! kill -0 \"$DUMPSTAR_SCCACHE_SERVER_PID\" 2>/dev/null; do :; done && \
         kill \"$DUMPSTAR_SCCACHE_SERVER_PID\" && { wait; \"$RUSTC_WRAPPER\" rustc -vV 2>&1; }",
    );
    assert_eq!(status, Some(1), "{out}");
    let pid = out
        .lines()
        .find_map(|line| line.strip_prefix("PID="))
        .unwrap_or_else(|| panic!("no PID: {out}"));
    let lost =
        format!("sccache server (pid {pid}) exited since enable — refusing to compile uncached");
    assert!(out.contains(&lost), "{out}");
    assert!(out.contains("server said: bye"), "{out}");
    let calls = sandbox.log("sccache.log");
    assert!(!calls.contains("rustc -vV"), "sccache ran: {calls}");
}

#[test_id(t58xmxk)]
#[test]
fn required_cache_wrapper_is_named_sccache_and_passes_through_to_the_pinned_binary() {
    let sandbox = Sandbox::new();
    sccache_with_server(&sandbox, LIVE_SERVER);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let (status, out) = run_with_server(
        &sandbox,
        "required",
        listener.local_addr().unwrap().port(),
        "dumpstar_rust_cache_enable || exit 9; echo \"NAME=$(basename \"$RUSTC_WRAPPER\")\"; \
         \"$RUSTC_WRAPPER\" rustc -vV 2>&1; rc=$?; kill \"$DUMPSTAR_SCCACHE_SERVER_PID\"; exit $rc",
    );
    assert_eq!(status, Some(0), "{out}");
    assert!(out.lines().any(|line| line == "NAME=sccache"), "{out}");
    // Only the pinned stub writes this log.
    let calls = sandbox.log("sccache.log");
    assert!(calls.lines().any(|line| line == "rustc -vV"), "{calls}");
    let built = sandbox.log("rustc.log");
    assert!(built.contains("--edition 2024"), "rustc: {built:?}\n{out}");
    assert!(
        built.contains("crates/dumpstar-cli/src/bin_sccache_guard.rs"),
        "rustc: {built:?}\n{out}"
    );
}

#[test_id(tgfvb1n)]
#[test]
fn required_cache_fails_when_the_guard_does_not_build() {
    let sandbox = Sandbox::new();
    sccache_with_server(&sandbox, LIVE_SERVER);
    sandbox.stub(
        "bin/rustc",
        "#!/bin/sh\necho 'error: stub rustc refused' >&2\nexit 1\n",
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let (status, out) = run_with_server(
        &sandbox,
        "required",
        listener.local_addr().unwrap().port(),
        "dumpstar_rust_cache_enable; rc=$?; echo \"WRAPPER=${RUSTC_WRAPPER-unset}\"; \
         wait \"$DUMPSTAR_SCCACHE_SERVER_PID\"; echo \"SERVER_EXIT=$?\"; exit $rc",
    );
    assert_eq!(status, Some(1), "{out}");
    assert!(
        out.contains("the sccache guard did not build: error: stub rustc refused"),
        "{out}"
    );
    assert!(out.lines().any(|line| line == "WRAPPER=unset"), "{out}");
    // 143: ended by enable's TERM, not by outliving its sleep.
    assert!(out.lines().any(|line| line == "SERVER_EXIT=143"), "{out}");
}

#[test_id(t3liuob)]
#[test]
fn the_guard_refuses_an_unset_variable_by_name_and_runs_nothing() {
    let sandbox = Sandbox::new();
    sccache_with_server(&sandbox, LIVE_SERVER);
    let pinned = sandbox.path("sccache-dir/bin/sccache");
    let log = sandbox.path("server.log");
    let own = std::process::id().to_string();
    // This process stands in for a live server: only the missing name refuses.
    let all = [
        ("DUMPSTAR_SCCACHE_SERVER_PID", own.as_str()),
        ("DUMPSTAR_SCCACHE_REAL", pinned.to_str().unwrap()),
        ("DUMPSTAR_SCCACHE_SERVER_LOG", log.to_str().unwrap()),
    ];
    for (missing, _) in all {
        let out = sandbox
            .command(env!("CARGO_BIN_EXE_sccache"))
            .args(["rustc", "-vV"])
            .envs(all.into_iter().filter(|(name, _)| *name != missing))
            .output()
            .expect("the guard runs");
        assert_eq!(out.status.code(), Some(1), "{missing}: {out:?}");
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(said.contains(&format!("{missing} is not set")), "{said}");
        assert_eq!(sandbox.log("sccache.log"), "", "{missing}");
    }
}

#[test_id(tpvfd0v)]
#[test]
fn a_lost_server_under_on_is_said_once_and_the_run_goes_on_cold() {
    let sandbox = Sandbox::new();
    sccache_with_server(
        &sandbox,
        "echo \"server said: idle=$SCCACHE_IDLE_TIMEOUT\" >&2; exec sleep 30",
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    // The port is this test's listener, so enable can return before the stub has run.
    let (status, out) = run_with_server(
        &sandbox,
        "on",
        listener.local_addr().unwrap().port(),
        "dumpstar_rust_cache_enable && echo \"ENABLED=$RUSTC_WRAPPER\" && \
         until [ -s \"$DUMPSTAR_SCCACHE_SERVER_LOG\" ] || \
         ! kill -0 \"$DUMPSTAR_SCCACHE_SERVER_PID\" 2>/dev/null; do :; done && \
         kill \"$DUMPSTAR_SCCACHE_SERVER_PID\" && wait; \
         dumpstar_rust_cache_report clippy && echo \"WRAPPER=${RUSTC_WRAPPER-unset}\" && \
         dumpstar_rust_cache_report doctest",
    );
    assert_eq!(status, Some(0), "{out}");
    let pinned = sandbox.path("sccache-dir/bin/sccache");
    let want = format!("ENABLED={}", pinned.display());
    assert!(out.lines().any(|line| line == want), "{out}");
    assert_eq!(out.matches("exited since enable").count(), 1, "{out}");
    // The server's whole log, with the idle exit put past any test execution.
    assert!(out.contains("server said: idle=7200"), "{out}");
    assert!(out.contains("WRAPPER=unset"), "{out}");
    assert!(out.contains("(doctest): not in use"), "{out}");
}

#[test_id(tq3dozm)]
#[test]
fn only_a_cache_that_is_not_required_ignores_sccache_server_io_errors() {
    let sandbox = Sandbox::new();
    sccache_with_server(&sandbox, LIVE_SERVER);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    for (mode, ignore) in [("required", "unset"), ("on", "1")] {
        let (status, out) = run_with_server(
            &sandbox,
            mode,
            port,
            "dumpstar_rust_cache_enable && \
             echo \"IGNORE=${SCCACHE_IGNORE_SERVER_IO_ERROR-unset}\"",
        );
        assert_eq!(status, Some(0), "{mode}: {out}");
        let want = format!("IGNORE={ignore}");
        assert!(out.lines().any(|line| line == want), "{mode}: {out}");
    }
}

#[test_id(thx42i8)]
#[test]
fn a_live_server_reports_hits() {
    let sandbox = Sandbox::new();
    sccache_with_server(&sandbox, LIVE_SERVER);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let (status, out) = run_with_server(
        &sandbox,
        "required",
        listener.local_addr().unwrap().port(),
        "dumpstar_rust_cache_enable && echo \"PID=$DUMPSTAR_SCCACHE_SERVER_PID\" && \
         dumpstar_rust_cache_report clippy",
    );
    assert_eq!(status, Some(0), "{out}");
    assert!(out.contains("hits=1 misses=0"), "{out}");
    let pid = out
        .lines()
        .find_map(|line| line.strip_prefix("PID="))
        .unwrap_or_else(|| panic!("no PID: {out}"));
    // The server outlived the call, so `output()` did not wait on it: its
    // stdio is not the caller's.
    let killed = Command::new("bash")
        .args(["-c", "kill \"$1\"", "kill", pid])
        .status()
        .expect("kill runs");
    assert!(killed.success(), "server {pid} was not running: {out}");
}

#[test_id(t1nt3zl)]
#[test]
fn containerfile_builder_consumes_the_cache() {
    let containerfile = code("Containerfile");
    assert!(containerfile.contains("RUSTC_WRAPPER"));
    assert!(containerfile.contains("from=sccache-bin,source=/,target=/nix,ro"));
    assert!(containerfile.lines().any(|line| line == "ARG SCCACHE_BIN="));
}

#[test_id(tbxn8l8)]
#[test]
fn dead_sccache_server_fails_the_probe_says_why() {
    let sandbox = Sandbox::new();
    let sccache = sandbox.stub(
        "sccache",
        "#!/bin/sh\necho \"sccache: error: Timed out waiting for server startup.\" >&2\nexit 2\n",
    );
    let out = sandbox.probe(&sccache);
    assert!(!out.status.success(), "probe passed a dead server: {out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("did not start"), "{out:?}");
}

#[test_id(taend99)]
#[test]
fn working_sccache_passes_the_probe() {
    let sandbox = Sandbox::new();
    let sccache = sandbox.stub("sccache", "#!/bin/sh\nexec \"$@\"\n");
    let out = sandbox.probe(&sccache);
    assert!(out.status.success(), "{out:?}");
}

#[test_id(tswhtl9)]
#[test]
fn containerfile_probes_before_enabling_the_wrapper() {
    assert!(code("Containerfile").contains("sccache-probe.sh"));
}

#[test_id(ttb3n5h)]
#[test]
fn sccache_flag_a_failed_nix_build_fails_the_install_and_names_sccache() {
    let sandbox = Sandbox::new();
    sandbox.stub(
        "bin/nix",
        "#!/bin/sh\necho 'error: stub build failed' >&2\nexit 1\n",
    );
    sandbox.recording_curl("exit 22");
    let (out, text) = sandbox.runner_deps("--sccache", &[]);
    assert!(!out.status.success(), "{text}");
    assert!(text.contains("FAILED to install sccache"), "{text}");
    assert!(!text.contains("apt"), "{text}");
}

#[test_id(ta803k1)]
#[test]
fn sccache_flag_installs_with_nix_build_and_no_curl() {
    let sandbox = Sandbox::new();
    sandbox.stub("bin/nix", WORKING_NIX);
    sandbox.recording_curl("exit 22");
    let (out, text) = sandbox.runner_deps("--sccache", &[]);
    assert!(out.status.success(), "{text}");
    assert!(
        is_executable(&sandbox.path("sccache-dir/bin/sccache")),
        "{text}"
    );
    assert!(
        sandbox.log("nix.log").contains("build path:.#sccache"),
        "{text}"
    );
    assert_eq!(sandbox.log("curl.log"), "", "{text}");
}

#[test_id(tqdfttx)]
#[test]
fn sccache_flag_uses_a_daemon_installed_nix_that_is_not_on_path() {
    // The CI runner images: /nix is root's, and only a login shell has nix on
    // PATH. Installing a second Nix there fails.
    let sandbox = Sandbox::new();
    sandbox.stub("nix-system/bin/nix", WORKING_NIX);
    sandbox.recording_curl("exit 22");
    let (out, text) = sandbox.runner_deps("--sccache", &[]);
    assert!(out.status.success(), "{text}");
    assert!(
        is_executable(&sandbox.path("sccache-dir/bin/sccache")),
        "{text}"
    );
    assert_eq!(sandbox.log("curl.log"), "", "{text}");
}

#[test_id(tyqt8fr)]
#[test]
fn sccache_builds_without_reading_the_checkouts_git_directory() {
    // testenv mounts a worktree whose .git names a host path the container
    // lacks, so nix must not resolve the flake through git.
    let sandbox = Sandbox::new();
    sandbox.stub("bin/nix", WORKING_NIX);
    let (out, text) = sandbox.runner_deps("--sccache", &[]);
    assert!(out.status.success(), "{text}");
    let args = sandbox.log("nix.log");
    assert!(args.contains("build path:.#sccache"), "{args}");
    assert!(args.contains("--no-update-lock-file"), "{args}");
    assert_eq!(sandbox.log("nix.cwd"), "flake.lock\nflake.nix\n", "{text}");
}

#[test_id(ty0ivjf)]
#[test]
fn sccache_flag_replaces_the_curl_era_install() {
    let sandbox = Sandbox::new();
    sandbox.stub("bin/nix", WORKING_NIX);
    sandbox.stub("sccache-dir/sccache", "#!/bin/sh\n");
    let (out, text) = sandbox.runner_deps("--sccache", &[]);
    assert!(out.status.success(), "{text}");
    assert!(!sandbox.path("sccache-dir/sccache").exists(), "{text}");
    assert!(
        is_executable(&sandbox.path("sccache-dir/bin/sccache")),
        "{text}"
    );
}

#[test_id(tp5vfbj)]
#[test]
fn a_nix_installer_failing_its_checksum_is_not_run() {
    let sandbox = Sandbox::new();
    let ran = sandbox.path("installer-ran");
    let installer = sandbox.stub("installer", &format!("touch '{}'\n", ran.display()));
    let checksum = sandbox.stub("installer.sha256", &"0".repeat(64));
    sandbox.nix_release(&installer, &checksum);
    let (out, text) = sandbox.runner_deps("--sccache", &[]);
    assert!(!out.status.success(), "{text}");
    assert!(text.contains("checksum"), "{text}");
    assert!(!ran.exists(), "{text}");
    let url = "https://releases.nixos.org/nix/nix-2.35.2/install";
    assert!(sandbox.log("curl.log").contains(url), "{text}");
}

#[test_id(tezb77o)]
#[test]
fn a_nix_installer_matching_its_checksum_runs_and_its_nix_installs_sccache() {
    let sandbox = Sandbox::new();
    let nix = sandbox.stub("nix.good", WORKING_NIX);
    let installer = sandbox.stub(
        "installer",
        &format!(
            "mkdir -p \"$HOME/.nix-profile/bin\" && cp '{}' \"$HOME/.nix-profile/bin/nix\"\n",
            nix.display()
        ),
    );
    let digest = Command::new("sha256sum")
        .arg(&installer)
        .output()
        .expect("sha256sum runs");
    let digest = String::from_utf8(digest.stdout).unwrap();
    // The published file is the bare digest.
    let checksum = sandbox.stub("installer.sha256", &digest[..64]);
    sandbox.nix_release(&installer, &checksum);
    // As root, the install would create the real /nix.
    sandbox.stub("bin/id", "#!/bin/sh\necho 1000\n");
    fs::create_dir(sandbox.path("home")).unwrap();
    let (out, text) = sandbox.runner_deps("--sccache", &[]);
    assert!(out.status.success(), "{text}");
    assert!(
        is_executable(&sandbox.path("sccache-dir/bin/sccache")),
        "{text}"
    );
}

#[test_id(t4e5koe)]
#[test]
fn a_root_bootstrap_creates_nix_itself_and_needs_no_build_users_group() {
    // The bare tier container: root, no sudo, no nixbld group.
    let sandbox = Sandbox::new();
    let nix = sandbox.stub(
        "nix.good",
        &WORKING_NIX.replacen(
            '\n',
            "\nprintf %s \"$NIX_CONFIG\" >\"$HOME/nix.config\"\n",
            1,
        ),
    );
    let installer = sandbox.stub(
        "installer",
        &format!(
            "printf %s \"$NIX_CONFIG\" >\"$HOME/installer.config\"\n\
             mkdir -p \"$HOME/.nix-profile/bin\" && cp '{}' \"$HOME/.nix-profile/bin/nix\"\n",
            nix.display()
        ),
    );
    let digest = Command::new("sha256sum")
        .arg(&installer)
        .output()
        .expect("sha256sum runs");
    let digest = String::from_utf8(digest.stdout).unwrap();
    let checksum = sandbox.stub("installer.sha256", &digest[..64]);
    sandbox.nix_release(&installer, &checksum);
    sandbox.stub("bin/id", "#!/bin/sh\necho 0\n");
    // Records a request for /nix instead of touching the real one.
    sandbox.stub(
        "bin/mkdir",
        r#"#!/bin/sh
for a; do
    [ "$a" = /nix ] && echo "$*" >>"$(dirname "$HOME")/mkdir.log" && exit 0
done
exec /bin/mkdir "$@"
"#,
    );
    fs::create_dir(sandbox.path("home")).unwrap();
    let (out, text) = sandbox.runner_deps("--sccache", &[]);
    assert!(out.status.success(), "{text}");
    assert_eq!(sandbox.log("mkdir.log"), "-p -m 0755 /nix\n", "{text}");
    for seen in ["home/installer.config", "home/nix.config"] {
        assert_eq!(sandbox.log(seen), "build-users-group =", "{seen}: {text}");
    }
}

/// The full install on a box where every other checked dependency is present.
fn baked_full_install(sandbox: &Sandbox) -> (Output, String) {
    baked_full_install_checking(sandbox, "sccache")
}

/// As `baked_full_install`, with `groups` as the checked dependency groups.
fn baked_full_install_checking(sandbox: &Sandbox, groups: &str) -> (Output, String) {
    sandbox.stub(
        "bin/rustup",
        "#!/bin/sh\necho '1.101.0-x86_64-unknown-linux-gnu (default)'\n",
    );
    // The first thing past the fast path is apt's `dpkg -s`: a missed fast path
    // ends there, before it can install anything on this machine.
    sandbox.stub("bin/dpkg", "#!/bin/sh\nkill $PPID\n");
    // An empty mode argument is the full install.
    sandbox.runner_deps("", &[("DUMPSTAR_RUNNER_DEPS_ONLY", groups)])
}

/// An sccache left at the out-link by an earlier flake.lock.
fn old_sccache(sandbox: &Sandbox) {
    sandbox.stub(
        "sccache-dir/bin/sccache",
        "#!/bin/sh\necho 'sccache 0.17.0'\n",
    );
}

fn assert_fast_path_built_sccache(sandbox: &Sandbox, out: &Output, text: &str) {
    assert!(out.status.success(), "{text}");
    assert!(
        sandbox.log("nix.log").contains("build path:.#sccache"),
        "{text}"
    );
    assert!(text.contains("everything already present"), "{text}");
}

#[test_id(t190d1i)]
#[test]
fn full_install_fast_path_brings_an_existing_sccache_to_the_flake_pin() {
    let sandbox = Sandbox::new();
    sandbox.stub("bin/nix", WORKING_NIX);
    old_sccache(&sandbox);
    let (out, text) = baked_full_install(&sandbox);
    assert_fast_path_built_sccache(&sandbox, &out, &text);
}

#[test_id(tc4bmsy)]
#[test]
fn full_install_fast_path_installs_an_absent_sccache() {
    let sandbox = Sandbox::new();
    sandbox.stub("bin/nix", WORKING_NIX);
    let (out, text) = baked_full_install(&sandbox);
    assert_fast_path_built_sccache(&sandbox, &out, &text);
    assert!(
        is_executable(&sandbox.path("sccache-dir/bin/sccache")),
        "{text}"
    );
}

#[test_id(tfnsd5l)]
#[test]
fn full_install_fast_path_a_failed_nix_build_fails_the_run_and_names_sccache() {
    let sandbox = Sandbox::new();
    sandbox.stub("bin/nix", "#!/bin/sh\nexit 1\n");
    old_sccache(&sandbox);
    let (out, text) = baked_full_install(&sandbox);
    assert!(!out.status.success(), "{text}");
    assert!(text.contains("FAILED to install sccache"), "{text}");
}

/// The sha256 of the checkout's `flake.nix` followed by its `flake.lock`.
fn flake_sha256(sandbox: &Sandbox) -> String {
    let out = sandbox
        .command("bash")
        .args(["-c", "cat flake.nix flake.lock | sha256sum | cut -d' ' -f1"])
        .output()
        .expect("bash runs");
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

const STAMP: &str = "sccache-dir.flake-sha256";

/// What a build of the current flake inputs leaves beside the out-link.
fn current_stamp(sandbox: &Sandbox) {
    fs::write(sandbox.path(STAMP), format!("{}\n", flake_sha256(sandbox))).unwrap();
}

fn assert_sccache_reported_current(sandbox: &Sandbox, out: &Output, text: &str) {
    assert!(out.status.success(), "{text}");
    assert_eq!(sandbox.log("nix.log"), "", "{text}");
    assert!(
        text.contains("sccache current (flake inputs unchanged): sccache 0.17.0"),
        "{text}"
    );
}

#[test_id(tu9n4t6)]
#[test]
fn full_install_fast_path_runs_no_nix_for_a_current_sccache() {
    let sandbox = Sandbox::new();
    sandbox.stub("bin/nix", WORKING_NIX);
    old_sccache(&sandbox);
    current_stamp(&sandbox);
    let (out, text) = baked_full_install(&sandbox);
    assert_sccache_reported_current(&sandbox, &out, &text);
    assert!(text.contains("everything already present"), "{text}");
}

#[test_id(tunj64q)]
#[test]
fn sccache_flag_runs_no_nix_for_a_current_sccache() {
    let sandbox = Sandbox::new();
    sandbox.stub("bin/nix", WORKING_NIX);
    old_sccache(&sandbox);
    current_stamp(&sandbox);
    let (out, text) = sandbox.runner_deps("--sccache", &[]);
    assert_sccache_reported_current(&sandbox, &out, &text);
}

#[test_id(tzkxmtk)]
#[test]
fn full_install_fast_path_rebuilds_a_sccache_stamped_for_other_flake_inputs() {
    let sandbox = Sandbox::new();
    sandbox.stub("bin/nix", WORKING_NIX);
    old_sccache(&sandbox);
    fs::write(sandbox.path(STAMP), format!("{}\n", "0".repeat(64))).unwrap();
    let (out, text) = baked_full_install(&sandbox);
    assert_fast_path_built_sccache(&sandbox, &out, &text);
    assert_eq!(sandbox.log(STAMP).trim(), flake_sha256(&sandbox), "{text}");
}

#[test_id(ths66az)]
#[test]
fn full_install_fast_path_rebuilds_a_stamped_sccache_that_does_not_run() {
    let sandbox = Sandbox::new();
    sandbox.stub("bin/nix", WORKING_NIX);
    sandbox.stub("sccache-dir/bin/sccache", "#!/bin/sh\nexit 126\n");
    current_stamp(&sandbox);
    let (out, text) = baked_full_install(&sandbox);
    assert_fast_path_built_sccache(&sandbox, &out, &text);
}

#[test_id(teqbay8)]
#[test]
fn a_successful_sccache_build_stamps_the_flake_inputs() {
    let sandbox = Sandbox::new();
    sandbox.stub("bin/nix", WORKING_NIX);
    let (out, text) = sandbox.runner_deps("--sccache", &[]);
    assert!(out.status.success(), "{text}");
    assert_eq!(sandbox.log(STAMP).trim(), flake_sha256(&sandbox), "{text}");
}

#[test_id(teu52id)]
#[test]
fn the_stamp_names_the_inputs_that_were_built_when_the_checkout_changes_mid_build() {
    let sandbox = Sandbox::new();
    // A checkout of its own, so the build can change its lock.
    let script = sandbox.stub(
        "checkout/deploy/runner-deps.sh",
        &read("deploy/runner-deps.sh"),
    );
    let lock = sandbox.stub("checkout/flake.lock", "built\n");
    sandbox.stub("checkout/flake.nix", "{ }\n");
    sandbox.stub(
        "bin/nix",
        &WORKING_NIX.replacen("\n", &format!("\necho pulled >'{}'\n", lock.display()), 1),
    );
    let out = sandbox
        .command("bash")
        .arg(&script)
        .arg("--sccache")
        .env("PATH", sandbox.stub_path())
        .output()
        .expect("bash runs");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(fs::read_to_string(&lock).unwrap(), "pulled\n");
    let built = sandbox
        .command("bash")
        .args(["-c", "printf '{ }\\nbuilt\\n' | sha256sum | cut -d' ' -f1"])
        .output()
        .expect("bash runs");
    assert_eq!(
        sandbox.log(STAMP),
        String::from_utf8_lossy(&built.stdout),
        "{out:?}"
    );
}

#[test_id(tzzowpw)]
#[test]
fn a_failed_sccache_build_leaves_no_stamp() {
    let sandbox = Sandbox::new();
    sandbox.stub("bin/nix", "#!/bin/sh\nexit 1\n");
    // A matching stamp with no binary behind it, so the build is attempted.
    current_stamp(&sandbox);
    let (out, text) = sandbox.runner_deps("--sccache", &[]);
    assert!(!out.status.success(), "{text}");
    assert!(text.contains("FAILED to install sccache"), "{text}");
    assert!(!sandbox.path(STAMP).exists(), "{text}");
}

#[test_id(t6x2e5g)]
#[test]
fn full_install_fast_path_reports_how_long_each_check_group_took() {
    let sandbox = Sandbox::new();
    sandbox.stub("bin/nix", WORKING_NIX);
    let script = read("deploy/runner-deps.sh");
    let nextest = script
        .lines()
        .find_map(|line| line.strip_prefix("NEXTEST_VERSION="))
        .expect("runner-deps.sh pins cargo-nextest");
    sandbox.stub(
        "bin/cargo",
        &format!("#!/bin/sh\necho 'cargo-nextest {nextest}'\n"),
    );
    sandbox.stub("bin/rustc", "#!/bin/sh\necho 'rustc 1.101.0'\n");
    sandbox.stub("bin/node", "#!/bin/sh\necho v22.0.0\n");
    sandbox.stub("bin/npm", "#!/bin/sh\necho 10.0.0\n");
    let groups = "rust nextest node";
    let (out, text) = baked_full_install_checking(&sandbox, groups);
    assert_fast_path_built_sccache(&sandbox, &out, &text);

    let mut timed = Vec::new();
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("runner-deps: check ") else {
            continue;
        };
        let (group, time) = rest.split_once(' ').expect(line);
        let seconds = time.strip_suffix('s').expect(line);
        let (whole, hundredths) = seconds.split_once('.').expect(line);
        assert!(whole.parse::<u32>().is_ok(), "{line}");
        assert_eq!(hundredths.len(), 2, "{line}");
        assert!(hundredths.parse::<u32>().is_ok(), "{line}");
        timed.push(group);
    }
    let expected: Vec<_> = groups.split(' ').chain(["pinned-toolchain"]).collect();
    assert_eq!(timed, expected, "{text}");
    // The checks' own notes stay out of the fast path's log.
    assert!(!text.contains("node v22.0.0"), "{text}");
}

/// uid 0 as sudo leaves it for the developer `dev`, with a `curl` that would
/// record any fetch.
fn sudo_root() -> Sandbox {
    let sandbox = Sandbox::new();
    sandbox.stub("bin/id", "#!/bin/sh\necho 0\n");
    sandbox.recording_curl("exit 22");
    sandbox
}

#[test_id(tkcklim)]
#[test]
fn a_sudo_root_full_install_refuses_and_names_the_user_command() {
    let sandbox = sudo_root();
    // Were the guard to fail, these keep a full install off the real machine.
    sandbox.stub("bin/nix", "#!/bin/sh\nexit 1\n");
    for tool in [
        "apt-get", "sudo", "cargo", "rustup", "loginctl", "usermod", "sysctl",
    ] {
        sandbox.stub(&format!("bin/{tool}"), "#!/bin/sh\nexit 1\n");
    }
    for mode in ["", "--sccache"] {
        let (out, text) = sandbox.runner_deps(mode, &[("SUDO_USER", "dev")]);
        assert!(!out.status.success(), "{mode:?}: {text}");
        assert!(text.contains("REFUSED"), "{mode:?}: {text}");
        assert!(
            text.contains("bash deploy/runner-deps.sh"),
            "{mode:?}: {text}"
        );
        assert_eq!(sandbox.log("curl.log"), "", "{mode:?}: {text}");
    }
}

#[test_id(tzhe3m9)]
#[test]
fn a_sudo_root_install_runs_when_root_is_claimed() {
    let sandbox = sudo_root();
    sandbox.stub("bin/nix", WORKING_NIX);
    let (out, text) = sandbox.runner_deps(
        "--sccache",
        &[("SUDO_USER", "dev"), ("DUMPSTAR_RUNNER_DEPS_FOR_ROOT", "1")],
    );
    assert!(out.status.success(), "{text}");
    assert!(
        is_executable(&sandbox.path("sccache-dir/bin/sccache")),
        "{text}"
    );
}

#[test_id(t15svcb)]
#[test]
fn check_is_not_refused_under_sudo() {
    let (_, text) = sudo_root().runner_deps(
        "--check",
        &[
            ("SUDO_USER", "dev"),
            ("DUMPSTAR_RUNNER_DEPS_ONLY", "sccache"),
        ],
    );
    assert!(!text.contains("REFUSED"), "{text}");
    assert!(text.contains("MISSING sccache"), "{text}");
}

#[test_id(t169y6b)]
#[test]
fn roots_own_sudo_is_not_refused() {
    let sandbox = sudo_root();
    sandbox.stub("bin/nix", WORKING_NIX);
    let (out, text) = sandbox.runner_deps("--sccache", &[("SUDO_USER", "root")]);
    assert!(out.status.success(), "{text}");
}

#[test_id(t41lfjh)]
#[test]
fn check_reports_a_missing_sccache() {
    let (out, text) =
        Sandbox::new().runner_deps("--check", &[("DUMPSTAR_RUNNER_DEPS_ONLY", "sccache")]);
    assert!(!out.status.success(), "{text}");
    assert!(text.contains("MISSING sccache"), "{text}");
}

#[test_id(t7s13xs)]
#[test]
fn flake_declares_the_sccache_package() {
    assert!(code("flake.nix").contains("packages.${system}.sccache = pkgs.sccache;"));
}

#[test_id(ta1h383)]
#[test]
fn ci_entry_installs_sccache_before_ci_sh_requires_it() {
    let entry = code(".spira/testenv.toml");
    let entry = entry
        .lines()
        .find_map(|line| line.strip_prefix("ci_entry = "))
        .expect("a ci_entry line");
    let (_, after_install) = entry
        .split_once("runner-deps.sh --sccache && ")
        .unwrap_or_else(|| panic!("ci_entry does not install sccache: {entry}"));
    assert!(after_install.contains("deploy/ci.sh"), "{entry}");
}

/// The `key = ` line of one `[tier.<name>]` section of `.spira/testenv.toml`.
fn testenv_tier_line(tier: &str, key: &str) -> String {
    let header = format!("[tier.{tier}]");
    let prefix = format!("{key} = ");
    table(&read(".spira/testenv.toml"), &header)
        .iter()
        .find_map(|line| line.strip_prefix(&prefix))
        .unwrap_or_else(|| panic!("{header} has no {key} line"))
        .to_owned()
}

#[test_id(tkhglj4)]
#[test]
fn testenv_rust_tier_installs_sccache_and_requires_the_cache() {
    let argv = testenv_tier_line("rust", "argv");
    let (_, after_fetch) = argv
        .split_once("runner-deps.sh --sccache && ")
        .unwrap_or_else(|| panic!("rust tier does not install sccache: {argv}"));
    assert!(after_fetch.contains("deploy/ci.sh"), "{argv}");
    assert!(argv.contains("xz-utils ca-certificates"), "{argv}");
    let env = testenv_tier_line("rust", "env");
    for setting in [
        r#"DUMPSTAR_RUST_CACHE = "required""#,
        r#"DUMPSTAR_RUNNER_DEPS_ONLY = "base rust nextest sccache""#,
    ] {
        assert!(
            env.contains(setting),
            "rust tier env lacks {setting}: {env}"
        );
    }
}

#[test_id(twou646)]
#[test]
fn testenv_isolation_tier_runs_in_the_rust_image() {
    // Without the group list, ci.sh's dependency check demands podman, node and
    // chromium, which the image lacks, and no isolation test runs.
    let env = testenv_tier_line("isolation", "env");
    assert!(
        env.contains(r#"DUMPSTAR_RUNNER_DEPS_ONLY = "base rust""#),
        "isolation tier checks every runner-deps group: {env}"
    );
    let argv = testenv_tier_line("isolation", "argv");
    // The Nix installer, which `--sccache` runs here too, unpacks a .tar.xz.
    for step in [
        "apt-get install",
        "xz-utils ca-certificates",
        "runner-deps.sh --sccache && ",
    ] {
        let (_, after_step) = argv
            .split_once(step)
            .unwrap_or_else(|| panic!("isolation tier lacks `{step}`: {argv}"));
        assert!(after_step.contains("deploy/ci.sh"), "{argv}");
    }
}

//! Run the identity unit tests embedded beside their build-script implementation, and drive the
//! production build script through Cargo to prove its frontend change detection.
#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
#[expect(
    dead_code,
    reason = "the build script is included here only to run its unit tests"
)]
#[path = "../build.rs"]
mod build_script;

use aster_forge_utils::raii::TempDirGuard;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::SystemTime;

const FIXTURE_PACKAGE: &str = "build_script_frontend";

/// A standalone package built by the production `build.rs`, with its own target directory.
struct Fixture(TempDirGuard);

/// One build of the fixture: which frontend the binary embeds and when Cargo last invoked the
/// build script (`run/invoked.timestamp`, not the second-resolution build time).
#[derive(Debug, PartialEq, Eq)]
struct Build {
    frontend: String,
    script_invoked: SystemTime,
}

impl Fixture {
    fn new() -> Self {
        let root = TempDirGuard::new(
            std::env::temp_dir().join(format!("aster-build-frontend-{}", uuid::Uuid::new_v4())),
            "production build script fixture",
        );
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let fixture = manifest_dir.join("tests/fixtures").join(FIXTURE_PACKAGE);
        std::fs::create_dir_all(root.path().join("src")).unwrap();
        // The build script fingerprints the migration sources, so the directory must exist.
        std::fs::create_dir_all(root.path().join("crates/aster_drive_migration/src")).unwrap();
        for name in ["Cargo.toml", "src/main.rs"] {
            std::fs::copy(fixture.join(name), root.path().join(name)).unwrap();
        }
        std::fs::copy(manifest_dir.join("build.rs"), root.path().join("build.rs")).unwrap();
        let fixture = Self(root);
        fixture.write_real_frontend("real frontend");
        let output = fixture
            .cargo()
            .args(["generate-lockfile", "--offline"])
            .output()
            .unwrap();
        assert_success(&output);
        fixture
    }

    fn dist(&self) -> PathBuf {
        self.0.path().join("frontend-panel/dist")
    }

    fn write_real_frontend(&self, content: &str) {
        std::fs::create_dir_all(self.dist()).unwrap();
        std::fs::write(self.dist().join("index.html"), content).unwrap();
    }

    /// Cargo with a sanitized child environment; the global test environment is never changed.
    fn cargo(&self) -> Command {
        let mut command = self.command(env!("CARGO"));
        command.env("CARGO_TARGET_DIR", self.0.path().join("target"));
        command
    }

    fn command(&self, program: impl AsRef<OsStr>) -> Command {
        let mut command = Command::new(program);
        for (key, _) in std::env::vars_os() {
            let name = key.to_string_lossy();
            if name.starts_with("GIT_")
                || name.starts_with("ASTER_")
                || name.starts_with("LLVM_PROFILE_")
                || name.contains("CARGO_LLVM_COV")
            {
                command.env_remove(key);
            }
        }
        for name in [
            "RUSTFLAGS",
            "CARGO_ENCODED_RUSTFLAGS",
            "CARGO_BUILD_BUILD_DIR",
            "CARGO_BUILD_TARGET",
            "RUSTC_WORKSPACE_WRAPPER",
            "RUSTC_WRAPPER",
        ] {
            command.env_remove(name);
        }
        command
            .current_dir(self.0.path())
            .env("GIT_OPTIONAL_LOCKS", "0")
            // The fixture must not inherit the identity of a checkout it happens to live in.
            .env("GIT_CEILING_DIRECTORIES", self.0.path().parent().unwrap());
        command
    }

    fn build(&self) -> Build {
        let output = self
            .cargo()
            .args(["build", "--offline", "--locked", "--message-format=json"])
            .args(["--target", &host_target()])
            .output()
            .unwrap();
        assert_success(&output);
        let messages: Vec<serde_json::Value> = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let out_dir = messages
            .iter()
            .find(|message| {
                message["reason"] == "build-script-executed"
                    && message["package_id"]
                        .as_str()
                        .is_some_and(|id| id.contains(FIXTURE_PACKAGE))
            })
            .expect("Cargo reports the fixture's build script")["out_dir"]
            .as_str()
            .unwrap()
            .to_owned();
        let executable = messages
            .iter()
            .find(|message| {
                message["reason"] == "compiler-artifact"
                    && message["target"]["name"] == FIXTURE_PACKAGE
                    && message["executable"].is_string()
            })
            .expect("Cargo reports the fixture executable")["executable"]
            .as_str()
            .unwrap()
            .to_owned();
        // Cargo 1.100 keeps the timestamp under run/; older layouts kept it beside out/.
        let script_dir = Path::new(&out_dir).parent().unwrap();
        let script_invoked = [
            script_dir.join("run/invoked.timestamp"),
            script_dir.join("invoked.timestamp"),
        ]
        .into_iter()
        .find_map(|path| std::fs::metadata(path).ok())
        .expect("Cargo records when it invoked the build script")
        .modified()
        .unwrap();
        let output = self.command(executable).output().unwrap();
        assert_success(&output);
        Build {
            frontend: String::from_utf8(output.stdout).unwrap().trim().to_owned(),
            script_invoked,
        }
    }

    /// Whether this host can create the directory symlink the build script watches a missing
    /// dist through. Without it (Windows without the symlink privilege) the script falls back to
    /// watching the missing path, which reruns every build.
    fn directory_links_supported(&self) -> bool {
        let target = self.0.path().join("link-probe-target");
        let link = self.0.path().join("link-probe");
        #[cfg(unix)]
        let created = std::os::unix::fs::symlink(&target, &link);
        #[cfg(windows)]
        let created = std::os::windows::fs::symlink_dir(&target, &link);
        #[cfg(not(any(unix, windows)))]
        let created: std::io::Result<()> = Err(std::io::ErrorKind::Unsupported.into());
        let supported = created.is_ok();
        if supported {
            std::fs::remove_file(&link)
                .or_else(|_| std::fs::remove_dir(&link))
                .unwrap();
        }
        supported
    }

    /// An unchanged build while the dist is missing: fresh where the link exists, otherwise a
    /// rerun that still selects the fallback.
    fn assert_unchanged_missing_build(&self, previous: &Build, links: bool) {
        Self::tick();
        let build = self.build();
        if links {
            assert_eq!(
                &build, previous,
                "an unchanged missing dist must stay fresh"
            );
        } else {
            assert_eq!(build.frontend, "fallback");
            assert_ne!(build.script_invoked, previous.script_invoked);
        }
    }

    /// Lets the next filesystem change land after the last build script invocation even on
    /// filesystems with coarse timestamps.
    fn tick() {
        std::thread::sleep(std::time::Duration::from_millis(1_100));
    }
}

/// The host target, so a cross-compilation target in the user's Cargo config cannot make the
/// fixture build a binary this machine cannot run.
fn host_target() -> String {
    let output = Command::new("rustc").arg("-vV").output().unwrap();
    assert_success(&output);
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .expect("rustc -vV reports the host")
        .to_owned()
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn cargo_detects_frontend_dist_transitions_and_keeps_unchanged_builds_fresh() {
    let f = Fixture::new();
    let links = f.directory_links_supported();
    let real = f.build();
    assert_eq!(real.frontend, "real");
    Fixture::tick();
    assert_eq!(f.build(), real, "an unchanged real dist must stay fresh");

    std::fs::remove_dir_all(f.dist()).unwrap();
    Fixture::tick();
    let fallback = f.build();
    assert_eq!(fallback.frontend, "fallback");
    assert_ne!(fallback.script_invoked, real.script_invoked);
    // The missing dist must not leave a permanently stale input behind (#780).
    for _ in 0..2 {
        f.assert_unchanged_missing_build(&fallback, links);
    }
    // Neither the target directory nor frontend dependencies are build inputs.
    std::fs::create_dir_all(f.0.path().join("frontend-panel/node_modules/pkg")).unwrap();
    std::fs::write(
        f.0.path().join("frontend-panel/node_modules/pkg/index.js"),
        "x",
    )
    .unwrap();
    std::fs::write(f.0.path().join("target/scratch"), "artifact").unwrap();
    f.assert_unchanged_missing_build(&fallback, links);

    // Missing -> real is still detected without watching the missing path.
    f.write_real_frontend("rebuilt frontend");
    Fixture::tick();
    let restored = f.build();
    assert_eq!(restored.frontend, "real");
    assert_ne!(restored.script_invoked, fallback.script_invoked);
    Fixture::tick();
    assert_eq!(f.build(), restored);

    // Replacing the real dist is detected, and a second removal settles the same way.
    std::fs::write(f.dist().join("index.html"), "replaced frontend").unwrap();
    Fixture::tick();
    let replaced = f.build();
    assert_ne!(replaced.script_invoked, restored.script_invoked);
    std::fs::remove_dir_all(f.dist()).unwrap();
    Fixture::tick();
    let fallback_again = f.build();
    assert_eq!(fallback_again.frontend, "fallback");
    f.assert_unchanged_missing_build(&fallback_again, links);
}

#[test]
fn cargo_release_profile_still_rejects_a_missing_frontend() {
    let f = Fixture::new();
    std::fs::remove_dir_all(f.dist()).unwrap();
    let output = f
        .cargo()
        .args(["build", "--offline", "--locked", "--release"])
        .args(["--target", &host_target()])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("does not contain a production frontend for the release profile"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

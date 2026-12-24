//! `scripts/release.sh` up to the first time it touches the register: it
//! must judge the release with the binary, programme and key of the commit
//! being released, or stop. Run in a throwaway repository, with a `cargo`
//! that builds nothing and only reports what a test tells it to.
//!
//! What is modelled is a maintainer's slip, not an attacker: a changed
//! build profile or target directory, and a release resumed from the wrong
//! checkout.

#![expect(
    clippy::unwrap_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const REGISTER: &str = "examples/16_release_governance";

struct Repo {
    dir: tempfile::TempDir,
}

impl Repo {
    /// A repository whose one commit prepares v1.2.3, already pushed, with
    /// an old binary at the usual path.
    fn new() -> Self {
        let repo = Repo {
            dir: tempfile::tempdir().unwrap(),
        };
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for script in ["scripts/release.sh", "scripts/shared/built_cli.sh"] {
            repo.write(script, &fs::read_to_string(root.join(script)).unwrap());
            repo.executable(script);
        }
        repo.write("Cargo.toml", "version = \"1.2.3\"\n");
        repo.write("release-notes/v1.2.3.md", "Notes.\n");
        repo.write(
            &format!("{REGISTER}/release_governance.morph"),
            "released\n",
        );
        repo.write(&format!("{REGISTER}/release-register.pub"), "key\n");
        repo.write(".gitignore", "/target\n");
        repo.binary("target/debug/morpholog", "stale");
        repo.binary("target/elsewhere/morpholog", "fresh");
        repo.cargo(&["target/elsewhere/morpholog"], "exit 0");

        repo.git(&["init", "-q", "-b", "main"]);
        repo.git(&["init", "-q", "--bare", "../origin.git"]);
        repo.git(&["remote", "add", "origin", "../origin.git"]);
        repo.commit("the bump");
        repo
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join("work").join(name)
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.path(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn executable(&self, name: &str) {
        fs::set_permissions(self.path(name), fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A CLI that notes the first call it gets, with the rules and key
    /// beside it, and refuses it, which ends the run.
    fn binary(&self, name: &str, called: &str) {
        self.write(
            name,
            &format!(
                "#!/bin/sh\n\
                 here=$(dirname \"$0\")\n\
                 echo \"{called} $1\" $(cat \"$here\"/*.morph \"$here\"/*.pub) > \"$REGISTER_CALLS\"\n\
                 exit 1\n"
            ),
        );
        self.executable(name);
    }

    /// A `cargo` that reports these executables and then does `last`.
    fn cargo(&self, executables: &[&str], last: &str) {
        let mut script = String::from("#!/bin/sh\n");
        for name in executables {
            let message = serde_json::json!({
                "reason": "compiler-artifact",
                "target": {"name": "morpholog"},
                "executable": self.path(name),
            });
            script.push_str(&format!("echo '{message}'\n"));
        }
        script.push_str(&format!("{last}\n"));
        self.write("../bin/cargo", &script);
        self.executable("../bin/cargo");
    }

    fn git(&self, args: &[&str]) {
        let done = Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "tag.gpgsign=false",
            ])
            .args(args)
            .current_dir(self.path("."))
            .output()
            .unwrap();
        assert!(done.status.success(), "git {args:?}: {done:?}");
    }

    fn commit(&self, message: &str) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", message]);
        self.git(&["push", "-q", "origin", "main"]);
    }

    fn tag(&self) {
        self.git(&["tag", "-a", "v1.2.3", "-m", "v1.2.3"]);
    }

    /// Run the script: what it said on stderr, and what reached the
    /// register, if anything did.
    fn release(&self) -> (String, Option<String>) {
        let calls = self.dir.path().join("calls");
        let bin = self.dir.path().join("bin");
        let key = self.dir.path().join("key.pem");
        fs::write(&key, "").unwrap();
        // An earlier run's call must not pass for this one's.
        if calls.exists() {
            fs::remove_file(&calls).unwrap();
        }
        let path = std::env::var("PATH").unwrap();
        let done = Command::new("bash")
            .args(["scripts/release.sh", "v1.2.3"])
            .current_dir(self.path("."))
            .env("PATH", format!("{}:{path}", bin.display()))
            .env("RELEASE_SIGNING_KEY", &key)
            .env("RELEASE_DATABASE_URL", "postgres:///no_such_register")
            .env("REGISTER_CALLS", &calls)
            .output()
            .unwrap();
        assert!(!done.status.success(), "the stand-in never lets it finish");
        (
            String::from_utf8(done.stderr).unwrap(),
            fs::read_to_string(calls).ok().map(|c| c.trim().to_string()),
        )
    }
}

#[track_caller]
fn stopped(repo: &Repo, because: &str) {
    let (said, reached) = repo.release();
    assert_eq!(reached, None, "the register was reached: {said}");
    assert!(said.contains(because), "{said}");
}

#[test]
fn the_release_is_judged_by_what_its_own_commit_built() {
    let repo = Repo::new();
    let (said, reached) = repo.release();
    assert_eq!(
        reached.as_deref(),
        Some("fresh migrate released key"),
        "{said}"
    );

    // Resumed at the tag, once main has moved on.
    repo.tag();
    repo.write(&format!("{REGISTER}/release_governance.morph"), "later\n");
    repo.commit("a later change");
    repo.git(&["switch", "-q", "--detach", "v1.2.3"]);
    let (said, reached) = repo.release();
    assert_eq!(
        reached.as_deref(),
        Some("fresh migrate released key"),
        "{said}"
    );
}

#[test]
fn a_build_that_does_not_name_one_binary_stops_the_release() {
    let repo = Repo::new();
    repo.cargo(&["target/elsewhere/morpholog"], "exit 1");
    stopped(&repo, "no binary built from");
    repo.cargo(&[], "exit 0");
    stopped(&repo, "cargo reported 0 morpholog executables");
    repo.cargo(
        &["target/debug/morpholog", "target/elsewhere/morpholog"],
        "exit 0",
    );
    stopped(&repo, "cargo reported 2 morpholog executables");
}

#[test]
fn a_release_is_not_resumed_from_another_checkout() {
    let repo = Repo::new();
    repo.tag();

    repo.write("Cargo.toml", "version = \"1.2.3\"\n# edited\n");
    stopped(&repo, "the working tree is not clean");
    repo.git(&["checkout", "-q", "Cargo.toml"]);
    repo.write("scripts/new.sh", "");
    stopped(&repo, "the working tree is not clean");

    repo.commit("a later change");
    stopped(&repo, "the commit v1.2.3 names");
}

#[test]
fn a_git_that_fails_is_not_a_clean_checkout() {
    let repo = Repo::new();
    repo.write("Cargo.toml", "version = \"1.2.3\"\n# edited\n");
    repo.git(&["config", "status.renames", "nonsense"]);
    stopped(&repo, "git status failed");
}

#[test]
fn a_checkout_that_changes_during_the_build_stops_the_release() {
    let repo = Repo::new();
    repo.tag();
    repo.write(&format!("{REGISTER}/release_governance.morph"), "later\n");
    repo.commit("a later change");

    repo.git(&["switch", "-q", "--detach", "v1.2.3"]);
    repo.cargo(&["target/elsewhere/morpholog"], "git switch -q main");
    stopped(&repo, "the commit v1.2.3 names");

    repo.git(&["switch", "-q", "--detach", "v1.2.3"]);
    repo.cargo(
        &["target/elsewhere/morpholog"],
        "echo '# edited' >> Cargo.toml",
    );
    stopped(&repo, "the working tree is not clean");
}

// SPDX-License-Identifier: AGPL-3.0-or-later
//! End-to-end tests of `run`, `verify` and `check-config` through the
//! binary, on runs made by ont-runsim and a "share" on `/dev/shm` (tmpfs, a
//! different device from the temp dir). Each test skips when `/dev/shm` is
//! missing or on the same device.
#![cfg(target_os = "linux")]
#![allow(clippy::expect_used, missing_docs)]

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use assert_cmd::Command;
use predicates::prelude::*;

const TARGET: &str = "lab-share-01";

struct Env {
    dir: tempfile::TempDir,
    share: tempfile::TempDir,
    config: PathBuf,
}

impl Env {
    fn new(with_sentinel: bool) -> Option<Self> {
        let dir = tempfile::tempdir().expect("tempdir");
        let share = tempfile::tempdir_in("/dev/shm").ok()?;
        let dev = |p: &Path| std::fs::metadata(p).map(|m| m.dev()).ok();
        if dev(dir.path()) == dev(share.path()) {
            return None;
        }
        if with_sentinel {
            std::fs::write(
                share.path().join(".ont-offload-target"),
                format!("{TARGET}\n"),
            )
            .expect("sentinel");
        }
        for d in ["data", "state"] {
            std::fs::create_dir_all(dir.path().join(d)).expect("mkdir");
        }
        let config = dir.path().join("config.toml");
        std::fs::write(
            &config,
            format!(
                "dest_root = {:?}\ntarget_id = {TARGET:?}\nstate_dir = {:?}\n\
                 [guard]\nallowed_fstypes = [\"tmpfs\"]\n\
                 [transfer]\nmin_free = \"1MB\"\n[source]\nroot = {:?}\n",
                share.path().to_str().expect("utf8"),
                dir.path().join("state").to_str().expect("utf8"),
                dir.path().join("data").to_str().expect("utf8"),
            ),
        )
        .expect("config");
        Some(Self { dir, share, config })
    }

    fn data(&self) -> PathBuf {
        self.dir.path().join("data")
    }

    /// One finished run, made by ont-runsim on a fake clock.
    fn simulate(&self) -> PathBuf {
        let toml = "seed = 5\nhours = 0.5\n[fake]\nsize_scale = 0.0002\n\
                    [[runs]]\nexperiment = \"exp1\"\nsample = \"s1\"\n";
        let sc = ont_runsim::scenario::Scenario::from_toml(toml, None).expect("scenario");
        ont_runsim::engine::prepare_out(&self.data()).expect("out");
        let plans = ont_runsim::plan::build(&sc, SystemTime::UNIX_EPOCH).expect("plan");
        let mut e = ont_runsim::engine::Engine::new(&self.data(), plans).expect("engine");
        let mut t = 0.0;
        while !e.done() {
            e.advance_to(t).expect("advance");
            t += 300.0;
        }
        e.run_dirs().into_iter().next().expect("one run")
    }

    fn dest_of(&self, run: &Path) -> PathBuf {
        self.share
            .path()
            .join(run.strip_prefix(self.data()).expect("below data"))
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::cargo_bin("ont-offload").expect("binary builds");
        c.args(["--config", self.config.to_str().expect("utf8")])
            .args(args);
        c
    }
}

fn sim_manifest(data: &Path, run: &Path) -> PathBuf {
    ont_runsim::status::manifests_dir(data).join(format!(
        "{}.sha256",
        run.file_name().expect("name").to_string_lossy()
    ))
}

/// Verifies: SRS-SEL-001, SRS-SEL-006, SRS-SEL-007, SRS-VER-002, SRS-CLI-004
#[test]
fn run_copies_a_simulated_run_that_sha256sum_accepts() {
    let Some(env) = Env::new(true) else { return };
    let run = env.simulate();
    env.cmd(&["run", run.to_str().expect("utf8")])
        .assert()
        .success()
        .stdout(predicate::str::contains("COMPLETE"));
    let dest = env.dest_of(&run);
    for f in ["manifest.sha256", "run.json", "COMPLETE"] {
        assert!(dest.join(f).is_file(), "{f} missing");
    }
    // The simulator's own manifest agrees file by file.
    let rep =
        ont_runsim::check::check(&dest, &sim_manifest(&env.data(), &run), &[]).expect("check");
    assert!(rep.ok(), "{rep:?}");
    // And so does GNU sha256sum, when it is installed.
    if let Ok(out) = std::process::Command::new("sha256sum")
        .args(["--quiet", "-c", "manifest.sha256"])
        .current_dir(&dest)
        .output()
    {
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
}

/// Verifies: SRS-RES-004
#[test]
fn second_run_reports_already_complete() {
    let Some(env) = Env::new(true) else { return };
    let run = env.simulate();
    let r = run.to_str().expect("utf8");
    env.cmd(&["run", r]).assert().success();
    env.cmd(&["run", r])
        .assert()
        .success()
        .stdout(predicate::str::contains("already complete"));
}

/// Verifies: SRS-VER-003
#[test]
fn verify_writes_the_receipt_and_detects_a_changed_file() {
    let Some(env) = Env::new(true) else { return };
    let run = env.simulate();
    env.cmd(&["run", run.to_str().expect("utf8")])
        .assert()
        .success();
    let dest = env.dest_of(&run);
    let d = dest.to_str().expect("utf8");
    env.cmd(&["verify", d, "--source"]).assert().success();
    assert!(dest.join("VERIFIED.json").is_file());

    std::fs::remove_file(dest.join("VERIFIED.json")).expect("rm");
    let victim = dest.join("final_summary_FAQ00001_aaaaaaaa_00000000.txt");
    let victim = if victim.is_file() {
        victim
    } else {
        std::fs::read_to_string(dest.join("manifest.sha256"))
            .expect("manifest")
            .lines()
            .next()
            .and_then(|l| l.split_once("  "))
            .map(|(_, f)| dest.join(f))
            .expect("a file")
    };
    std::fs::write(&victim, b"tampered").expect("tamper");
    env.cmd(&["verify", d])
        .assert()
        .code(4)
        .stderr(predicate::str::contains("1 changed"));
    assert!(!dest.join("VERIFIED.json").exists());
}

/// Verifies: SRS-VER-006
#[test]
fn verify_out_writes_the_receipt_to_another_folder() {
    let Some(env) = Env::new(true) else { return };
    let run = env.simulate();
    env.cmd(&["run", run.to_str().expect("utf8")])
        .assert()
        .success();
    let dest = env.dest_of(&run);
    let d = dest.to_str().expect("utf8");

    let inside = dest.join("receipts");
    env.cmd(&["verify", d, "--out", inside.to_str().expect("utf8")])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("inside the run"));
    assert!(!inside.exists());

    let out = env.dir.path().join("receipts/run1");
    let o = out.to_str().expect("utf8");
    env.cmd(&["verify", d, "--source", "--out", o])
        .assert()
        .success()
        .stdout(predicate::str::contains(format!(
            "VERIFIED.json written to {o}"
        )));
    let receipt: serde_json::Value =
        serde_json::from_slice(&std::fs::read(out.join("VERIFIED.json")).expect("receipt"))
            .expect("json");
    assert_eq!(receipt["run"], d);
    assert_eq!(receipt["source_checked"], true);
    assert!(!dest.join("VERIFIED.json").exists());

    // The run folder itself is the same as no --out.
    env.cmd(&["verify", d, "--out", d]).assert().success();
    assert!(dest.join("VERIFIED.json").is_file());

    std::fs::remove_file(out.join("VERIFIED.json")).expect("rm");
    let victim = std::fs::read_to_string(dest.join("manifest.sha256"))
        .expect("manifest")
        .lines()
        .next()
        .and_then(|l| l.split_once("  "))
        .map(|(_, f)| dest.join(f))
        .expect("a file");
    std::fs::write(&victim, b"tampered").expect("tamper");
    env.cmd(&["verify", d, "--out", o]).assert().code(4);
    assert!(!out.join("VERIFIED.json").exists());
}

/// Verifies: SRS-GRD-001, SRS-CFG-004
#[test]
fn missing_sentinel_exits_2_and_writes_nothing() {
    let Some(env) = Env::new(false) else { return };
    let run = env.simulate();
    env.cmd(&["run", run.to_str().expect("utf8")])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("sentinel"));
    let left: Vec<_> = std::fs::read_dir(env.share.path()).expect("ls").collect();
    assert!(left.is_empty(), "share was written to: {left:?}");
}

/// Verifies: SRS-SEL-006, SRS-SEL-007, SRS-CFG-004, SRS-GRD-004
#[test]
fn check_config_lists_runs_and_their_destinations() {
    let Some(env) = Env::new(true) else { return };
    let run = env.simulate();
    let dest = env.dest_of(&run);
    env.cmd(&["check-config"]).assert().success().stdout(
        predicate::str::contains("runs detected: 1")
            .and(predicate::str::contains(dest.to_str().expect("utf8")))
            .and(predicate::str::contains("complete: final_summary"))
            .and(predicate::str::contains(
                "destination guard OK: sentinel matches, tmpfs",
            ))
            .and(predicate::str::contains("share write probe OK"))
            .and(predicate::str::contains("mode 0640")),
    );
    // The probe file is gone: only the sentinel and nothing else at the top.
    let left: Vec<String> = std::fs::read_dir(env.share.path())
        .expect("ls")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(".ont-offload-probe"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

/// A transfer folder as a second source: `check-config` lists its dataset
/// with its destination, `run` offloads it, and cleanup refuses it.
///
/// Verifies: SRS-SRC-001, SRS-SRC-002, SRS-SRC-004, SRS-SRC-005
#[test]
fn a_transfer_folder_source_through_the_binary() {
    let Some(env) = Env::new(true) else { return };
    let transfer = env.dir.path().join("transfer");
    let set = transfer.join("alice/set1");
    std::fs::create_dir_all(set.join("reads")).expect("mkdir");
    std::fs::write(set.join("reads/a.fastq"), "aaaa").expect("write");
    std::fs::write(set.join("READY"), "").expect("write");
    let text = std::fs::read_to_string(&env.config).expect("config");
    let text = text.replace("[source]\n", "[[source]]\nname = \"runs\"\n")
        + &format!(
            "[[source]]\nname = \"transfer\"\nroot = {:?}\nlayout = \"ready\"\ndest = \"transfer\"\n",
            transfer.to_str().expect("utf8")
        );
    std::fs::write(&env.config, text).expect("config");
    let dest = env.share.path().join("transfer/alice/set1");
    env.cmd(&["check-config"]).assert().success().stdout(
        predicate::str::contains("runs detected: 1")
            .and(predicate::str::contains(format!(
                "transfer/alice/set1  [READY; complete: READY] -> {}",
                dest.display()
            )))
            .and(predicate::str::contains("source[2] cleanup")),
    );
    env.cmd(&["run", set.to_str().expect("utf8")])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("transfer/alice/set1 -> ")
                .and(predicate::str::contains("COMPLETE")),
        );
    assert_eq!(
        std::fs::read_to_string(dest.join("reads/a.fastq")).expect("copy"),
        "aaaa"
    );
    env.cmd(&["verify", dest.to_str().expect("utf8"), "--source"])
        .assert()
        .success();
    env.cmd(&["cleanup", "--dry-run", set.to_str().expect("utf8")])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("never deletes its runs"));
}

fn copy_tree(from: &Path, to: &Path, skip_top: &[&str]) {
    for e in std::fs::read_dir(from).expect("ls") {
        let e = e.expect("entry");
        let name = e.file_name();
        if skip_top.iter().any(|s| name == *s) {
            continue;
        }
        let (src, dst) = (e.path(), to.join(&name));
        if src.is_dir() {
            std::fs::create_dir_all(&dst).expect("mkdir");
            copy_tree(&src, &dst, &[]);
        } else {
            std::fs::copy(&src, &dst).expect("copy");
        }
    }
}

/// Parallel run: the legacy service's copy is checked against our
/// manifest by `verify --against` and by the comparison script over the
/// whole share.
///
/// Verifies: SRS-VER-005
#[test]
fn legacy_copies_are_compared_with_our_manifests() {
    let Some(env) = Env::new(true) else { return };
    let run = env.simulate();
    env.cmd(&["run", run.to_str().expect("utf8")])
        .assert()
        .success();
    let dest = env.dest_of(&run);
    let rel = dest
        .strip_prefix(env.share.path())
        .expect("under the share");
    let legacy_root = env.dir.path().join("legacy");
    let legacy = legacy_root.join(rel);
    std::fs::create_dir_all(&legacy).expect("mkdir");
    copy_tree(&dest, &legacy, &["manifest.sha256", "run.json", "COMPLETE"]);

    env.cmd(&["verify", dest.to_str().expect("utf8"), "--against"])
        .arg(&legacy)
        .assert()
        .success()
        .stdout(predicate::str::contains("OK"));
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/compare-with-legacy.sh");
    let bin = assert_cmd::cargo::cargo_bin("ont-offload");
    let compare = || {
        std::process::Command::new("bash")
            .arg(&script)
            .arg(env.share.path())
            .arg(&legacy_root)
            .env("BIN", &bin)
            .output()
            .expect("bash runs")
    };
    let out = compare();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("1 match, 0 differ, 0 without"));

    // The legacy copy lost a file: both report it, nothing is written.
    let gone = std::fs::read_dir(legacy.join("pod5"))
        .ok()
        .and_then(|mut d| d.next())
        .map(|e| e.expect("entry").path())
        .expect("a pod5 file");
    std::fs::remove_file(&gone).expect("rm");
    env.cmd(&["verify", dest.to_str().expect("utf8"), "--against"])
        .arg(&legacy)
        .assert()
        .code(4)
        .stderr(predicate::str::contains("1 missing"));
    let out = compare();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("DIFFERS"));
    assert!(!dest.join("VERIFIED.json").exists());
}

/// Without a daemon, `retry RUN` offloads the run in the foreground and
/// `retry --all` is refused.
///
/// Verifies: SRS-RES-011, SRS-CLI-004
#[test]
fn retry_without_a_daemon_offloads_the_run_in_the_foreground() {
    let Some(env) = Env::new(true) else { return };
    let run = env.simulate();
    env.cmd(&["retry", "--all"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("no ont-offload is running"));
    env.cmd(&["retry", run.to_str().expect("utf8")])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("in the foreground").and(predicate::str::contains("COMPLETE")),
        );
    assert!(env.dest_of(&run).join("COMPLETE").is_file());
}

/// A process that is killed when the test ends.
struct Daemon(std::process::Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// With a daemon holding the state folder, `retry` leaves a request,
/// prints the daemon's answer, and exits 2 when no answer comes in time.
///
/// Verifies: SRS-RES-011
#[test]
fn retry_hands_the_request_to_the_running_daemon() {
    use ont_offload::sched::retry;
    let Some(env) = Env::new(true) else { return };
    let run = env.simulate();
    let state = env.dir.path().join("state");
    // A live process that is not this one stands in for the daemon.
    let daemon = Daemon(
        std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .expect("sleep"),
    );
    std::fs::write(
        state.join(ont_offload::sched::lock::LOCK),
        format!("{}\n", daemon.0.id()),
    )
    .expect("lock");

    // Nobody answers: exit 2 and the request stays for `watch`.
    env.cmd(&["retry", "--all", "--wait", "1s"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("did not answer"));
    let left = retry::pending(&ont_offload::fsio::RealFs, &state).expect("pending");
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].request.as_ref().expect("parses").run, None);
    retry::drop_request(&ont_offload::fsio::RealFs, &state, &left[0].id).expect("drop");

    // The "daemon" answers.
    let st = state.clone();
    let answering = std::thread::spawn(move || {
        for _ in 0..200 {
            let p = retry::pending(&ont_offload::fsio::RealFs, &st).expect("pending");
            if let Some(p) = p.first() {
                let req = p.request.clone().expect("parses");
                retry::answer(
                    &ont_offload::fsio::RealFs,
                    &st,
                    &p.id,
                    &retry::Answer {
                        runs: vec!["exp1/s1/RUN".into()],
                        files: 1,
                        runs_failed: 0,
                        answered_at: "2026-12-20T00:00:00Z".into(),
                    },
                )
                .expect("answer");
                return req;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        panic!("no request");
    });
    env.cmd(&["retry", run.to_str().expect("utf8")])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("1 failed file(s) in 1 run(s) queued again")
                .and(predicate::str::contains("exp1/s1/RUN")),
        );
    let req = answering.join().expect("answered");
    let canonical = std::fs::canonicalize(&run).expect("canonical");
    assert_eq!(req.run.as_deref(), canonical.to_str());
    // Nothing was copied by the command itself.
    assert!(!env.dest_of(&run).exists());
    drop(daemon);
}

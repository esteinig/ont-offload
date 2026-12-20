// SPDX-License-Identifier: AGPL-3.0-or-later
//! ont-offload: verified offload of ONT sequencing runs to mounted network storage.
//!
//! Module boundaries follow the design plan and the software items in
//! `compliance/architecture/`; behaviour is added release by release (see the
//! staged implementation plan in the docs). v0.1 provides the filesystem
//! layer ([`fsio`]) and configuration validation ([`config`], `check-config`).

pub mod bench;
pub mod cleanup;
pub mod cli;
pub mod config;
pub mod copy;
pub mod error;
pub mod fsio;
pub mod guard;
pub mod journal;
pub mod logging;
pub mod report;
pub mod run;
pub mod sched;
pub mod state;
pub mod tui;

pub use error::{Error, Result};

use std::io::Write;
use std::path::{Path, PathBuf};

use cli::{Cli, Command};
use fsio::{Fs, RealFs};
use guard::Guard;
use logging::escape_control;

/// Dispatch a parsed command.
///
/// Implements: SRS-CLI-001
///
/// # Errors
/// Returns the command's error; `main` maps it to an exit code.
#[allow(clippy::too_many_lines)]
pub fn execute(cli: &Cli) -> Result<()> {
    log::debug!("command: {:?}", cli.command);
    let out = &mut std::io::stdout();
    match &cli.command {
        Command::CheckConfig => check_config(&cli.global.config, &RealFs, None, out),
        Command::Init(args) => {
            config::init::run(args, &RealFs, &config::init::Host::current(), out)
        }
        Command::Run { path, completed } => {
            run_one(&cli.global.config, &RealFs, None, path, *completed, out)
        }
        Command::Retry {
            run,
            all: _,
            completed,
            wait,
        } => retry(
            &cli.global.config,
            &RealFs,
            None,
            run.as_deref(),
            *completed,
            wait,
            out,
        ),
        Command::Verify {
            run,
            source,
            against: None,
            out: receipt_dir,
        } => verify_run(&RealFs, run, *source, receipt_dir.as_deref(), out),
        Command::Verify {
            run,
            against: Some(other),
            ..
        } => compare_copy(&RealFs, run, other, out),
        Command::Watch { until_idle } => watch(
            &cli.global.config,
            std::sync::Arc::new(RealFs),
            None,
            *until_idle,
        ),
        Command::Status { json } => status(&cli.global.config, &RealFs, *json, out),
        Command::Bench {
            size,
            max_streams,
            no_chunks,
        } => {
            let size = config::units::parse_size(size).map_err(Error::Config)?;
            bench_share(
                &cli.global.config,
                &RealFs,
                None,
                size,
                *max_streams,
                !*no_chunks,
                out,
            )
        }
        Command::Cleanup { dry_run, run } => cleanup_runs(
            &cli.global.config,
            &RealFs,
            None,
            *dry_run,
            run.as_deref(),
            std::time::SystemTime::now(),
            out,
        ),
        Command::Report {
            kind: cli::ReportCmd::Status(a),
        } => report::status_report(
            &cli.global.config,
            &RealFs,
            &report::StatusArgs {
                from: a.from.clone(),
                to: a.to.clone(),
                month: a.month.clone(),
                last: a.last.clone(),
                state_dir: a.state_dir.clone(),
                log: a.log.clone(),
                out: a.out.clone(),
                format: a.format.clone(),
                check_destination: a.check_destination,
                appendix: a.appendix,
            },
            report::time::now(),
            out,
        ),
        Command::Report {
            kind: cli::ReportCmd::Verify(a),
        } => report::verification_report(
            &cli.global.config,
            &RealFs,
            &report::VerifyArgs {
                sim: a.sim.clone(),
                minknow: a.minknow.clone(),
                protocol: a.protocol.clone(),
                from: a.from.clone(),
                to: a.to.clone(),
                operator: a.operator.clone(),
                deviations: a.deviation.clone(),
                state_dir: a.state_dir.clone(),
                log: a.log.clone(),
                out: a.out.clone(),
                format: a.format.clone(),
            },
            report::time::now(),
            out,
        ),
        Command::Tui {
            state_dir,
            log,
            theme,
            refresh,
            bell,
            check,
        } => {
            let flags = tui::launch::Flags {
                state_dir: state_dir.clone(),
                log: log.clone(),
                theme: theme.clone(),
                refresh: refresh.clone(),
                bell: bell.map(|b| b == cli::Switch::On),
            };
            dashboard(
                &cli.global.config,
                &RealFs,
                &flags,
                *check,
                &|n| std::env::var(n).ok(),
                out,
            )
        }
    }
}

/// `tui [--check]`: the read-only dashboard. With `check`, print the
/// resolved settings and whether each file can be read instead. `env`
/// looks up an environment variable (tests pass their own).
///
/// Implements: SRS-TUI-009
///
/// # Errors
/// [`Error::Config`] for a bad setting, or when the binary was built
/// without the `tui` feature; terminal I/O errors.
pub fn dashboard(
    config_path: &Path,
    fs: &dyn Fs,
    flags: &tui::launch::Flags,
    check: bool,
    env: &dyn Fn(&str) -> Option<String>,
    out: &mut dyn Write,
) -> Result<()> {
    let launch = tui::launch::resolve(config_path, fs, flags, env)?;
    if check {
        write!(out, "{}", tui::launch::describe(&launch, fs))?;
        return Ok(());
    }
    #[cfg(feature = "tui")]
    {
        tui::app::run(&launch, fs)
    }
    #[cfg(not(feature = "tui"))]
    {
        Err(Error::Config(
            "this binary was built without the dashboard; build with `--features tui` \
             (`tui --check` works without it)"
                .into(),
        ))
    }
}

fn guard_for(cfg: &config::Config, mountinfo: Option<&Path>) -> Guard {
    let g = Guard::new(cfg);
    match mountinfo {
        Some(m) => g.with_mountinfo(m),
        None => g,
    }
}

/// `check-config`: validate the configuration, check the destination guard,
/// and list every detected run with its marker and destination.
///
/// `mountinfo` overrides `/proc/self/mountinfo` (tests).
///
/// When the guard passes, a probe file is written to the share and removed
/// again to show that this user can write there and who will own the
/// copies.
///
/// Implements: SRS-CFG-004, SRS-SEL-006, SRS-GRD-001, SRS-GRD-004
///
/// # Errors
/// [`Error::Config`] listing every problem, [`Error::Guard`] when the
/// destination is refused or cannot be written (after the runs are
/// listed); I/O errors.
pub fn check_config(
    path: &Path,
    fs: &dyn Fs,
    mountinfo: Option<&Path>,
    out: &mut dyn Write,
) -> Result<()> {
    let loaded = config::load(path, fs)?;
    let cfg = &loaded.config;
    for w in &loaded.warnings {
        log::warn!("{w}");
    }
    writeln!(
        out,
        "configuration: {}",
        escape_control(&path.to_string_lossy())
    )?;
    write!(out, "{}", cfg.summary())?;
    let det = run::detect(cfg, fs)?;
    for w in &det.warnings {
        log::warn!("{w}");
    }
    writeln!(out, "runs detected: {}", det.runs.len())?;
    for r in &det.runs {
        let mapped = cfg.dest_of(r.source, &r.rel).map_or_else(
            |e| format!("NOT MAPPED: {e}"),
            |d| escape_control(&cfg.dest_root.resolved.join(d).to_string_lossy()),
        );
        writeln!(
            out,
            "  {}  [{}; {}] -> {mapped}",
            escape_control(&r.label),
            escape_control(&r.marker),
            r.complete.as_deref().map_or_else(
                || "running or no complete marker".to_owned(),
                |c| format!("complete: {}", escape_control(c))
            )
        )?;
    }
    let guard = guard_for(cfg, mountinfo);
    match guard.check(fs) {
        Ok(m) => {
            writeln!(
                out,
                "destination guard OK: sentinel matches, {} mounted from {} at {}",
                m.fstype,
                escape_control(&m.source),
                escape_control(&m.point.to_string_lossy())
            )?;
            let probe = match guard::probe_write(guard.dest(), &cfg.transfer.modes.file, fs) {
                Ok(p) => p,
                Err(e) => {
                    writeln!(out, "share write probe FAILED: {e}")?;
                    return Err(e);
                }
            };
            writeln!(
                out,
                "share write probe OK{}: copies will be owned by uid {} gid {}, mode {:04o}",
                probe
                    .process
                    .map_or_else(String::new, |(u, g)| format!(" as uid {u} gid {g}")),
                probe.uid,
                probe.gid,
                probe.mode
            )?;
            for w in probe.warnings() {
                writeln!(out, "WARNING: {w}")?;
                log::warn!("{w}");
            }
        }
        Err(e) => {
            writeln!(out, "destination guard FAILED: {e}")?;
            return Err(e);
        }
    }
    writeln!(
        out,
        "configuration OK ({} warning(s))",
        loaded.warnings.len()
    )?;
    Ok(())
}

/// `retry <run> | --all`: try failed files again. With `watch` running on
/// the same `state_dir`, a request is handed to it and its answer printed;
/// otherwise `<run>` is offloaded in the foreground as by `run`.
///
/// Implements: SRS-RES-011
///
/// # Errors
/// [`Error::Config`] when the configuration does not load, `--all` is given
/// without a daemon, the request cannot be written or the daemon does not
/// answer within `wait`; as [`run_one`] without a daemon.
#[allow(clippy::too_many_arguments)]
pub fn retry(
    config_path: &Path,
    fs: &dyn Fs,
    mountinfo: Option<&Path>,
    run: Option<&Path>,
    completed: bool,
    wait: &str,
    out: &mut dyn Write,
) -> Result<()> {
    let wait = humantime::parse_duration(wait)
        .map_err(|e| Error::Config(format!("--wait {}: {e}", escape_control(wait))))?;
    let loaded = config::load(config_path, fs)?;
    let cfg = &loaded.config;
    let state_dir = &cfg.state_dir.resolved;
    let shown_state = escape_control(&state_dir.to_string_lossy());
    let Some(pid) = sched::lock::holder(fs, state_dir) else {
        let Some(run) = run else {
            return Err(Error::Config(format!(
                "no ont-offload is running on state_dir {shown_state}; failed files are tried \
                 again when `watch` starts. To retry one run now: ont-offload retry RUN"
            )));
        };
        writeln!(
            out,
            "no ont-offload is running on state_dir {shown_state}; offloading {} in the foreground",
            escape_control(&run.to_string_lossy())
        )?;
        return run_one(config_path, fs, mountinfo, run, completed, out);
    };
    let wanted = run.map(|r| {
        fs.canonicalize(r)
            .unwrap_or_else(|_| r.to_path_buf())
            .to_string_lossy()
            .into_owned()
    });
    let user = std::env::var("SUDO_USER")
        .or_else(|_| std::env::var("USER"))
        .ok()
        .filter(|u| !u.is_empty());
    let req = sched::retry::Request {
        run: wanted.clone(),
        requested_at: journal::now_rfc3339(),
        user,
    };
    let id = sched::retry::submit(fs, state_dir, &req).map_err(|e| {
        Error::Config(format!(
            "cannot write a retry request to {shown_state}/{}: {e}. \
             Run the command as the account of the service (for example with sudo -u)",
            sched::retry::REQUESTS
        ))
    })?;
    let which = wanted
        .as_deref()
        .map_or_else(|| "every run".to_owned(), escape_control);
    let t0 = std::time::Instant::now();
    loop {
        if let Some(ans) = sched::retry::take_answer(fs, state_dir, &id)? {
            if ans.files == 0 && ans.runs_failed == 0 {
                writeln!(
                    out,
                    "nothing to retry: no failed files in {which} (ont-offload pid {pid})"
                )?;
            } else {
                writeln!(
                    out,
                    "{} failed file(s){} in {} run(s) queued again by ont-offload (pid {pid}):",
                    ans.files,
                    if ans.runs_failed > 0 {
                        format!(" and {} failed run(s)", ans.runs_failed)
                    } else {
                        String::new()
                    },
                    ans.runs.len()
                )?;
                for r in &ans.runs {
                    writeln!(out, "  {}", escape_control(r))?;
                }
                writeln!(out, "follow them with: ont-offload status")?;
            }
            return Ok(());
        }
        if t0.elapsed() >= wait {
            return Err(Error::Config(format!(
                "ont-offload (pid {pid}) did not answer within {}; the request stays in \
                 {shown_state}/{} and `watch` handles it at its next scan",
                humantime::format_duration(wait),
                sched::retry::REQUESTS
            )));
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

/// `run <path> [--completed]`: offload one completed run in the foreground.
///
/// Implements: SRS-SEL-006, SRS-GRD-001, SRS-CLI-004, SRS-SRC-001
///
/// # Errors
/// As [`run::offload`]; [`Error::Failed`] when files failed.
pub fn run_one(
    config_path: &Path,
    fs: &dyn Fs,
    mountinfo: Option<&Path>,
    path: &Path,
    completed: bool,
    out: &mut dyn Write,
) -> Result<()> {
    let loaded = config::load(config_path, fs)?;
    let cfg = &loaded.config;
    for w in &loaded.warnings {
        log::warn!("{w}");
    }
    let shown = escape_control(&path.to_string_lossy());
    let real: PathBuf = fs
        .canonicalize(path)
        .map_err(|e| Error::Config(format!("run folder {shown}: {e}")))?;
    let Some(i) = cfg
        .source_index_of(&real)
        .filter(|i| real != cfg.sources[*i].root.resolved)
    else {
        let roots: Vec<String> = cfg
            .sources
            .iter()
            .map(|s| escape_control(&s.root.resolved.to_string_lossy()))
            .collect();
        return Err(Error::Config(format!(
            "run folder {shown} is not below source.root {}",
            roots.join(" or ")
        )));
    };
    let src = &cfg.sources[i];
    let root = &src.root.resolved;
    let run_m = run::Markers::new(&src.run_markers)?;
    let done_m = run::Markers::new(&src.complete_markers)?;
    let detected = run::inspect(fs, root, &real, &run_m, &done_m)?
        .ok_or_else(|| {
            Error::Config(format!(
                "{shown} is not a run: none of {} found in it",
                src.run_markers.join(", ")
            ))
        })?
        .of_source(cfg, i);
    let guard = guard_for(cfg, mountinfo);
    let _lock = sched::lock::InstanceLock::acquire(fs, &cfg.state_dir.resolved)?;
    let report = run::offload(cfg, fs, &guard, &detected, completed)?;
    writeln!(
        out,
        "{} -> {}: {}",
        escape_control(&detected.label),
        escape_control(&report.dest.to_string_lossy()),
        if report.already_complete {
            "already complete".to_owned()
        } else if report.failed.is_empty() {
            format!(
                "COMPLETE ({} files, {} copied, {} already there)",
                report.files, report.copied, report.skipped
            )
        } else {
            format!("{} of {} files FAILED", report.failed.len(), report.files)
        }
    )?;
    for (f, why) in &report.failed {
        writeln!(
            out,
            "  failed: {}: {}",
            escape_control(f),
            escape_control(why)
        )?;
    }
    if report.failed.is_empty() {
        Ok(())
    } else {
        Err(Error::Failed(report.failed.len()))
    }
}

/// `verify <run> --against <folder>`: check another copy of a run (the
/// legacy service's, in a parallel run) against this run's manifest.
/// Writes nothing.
///
/// Implements: SRS-VER-005
///
/// # Errors
/// [`Error::Integrity`] on any difference.
pub fn compare_copy(fs: &dyn Fs, run: &Path, other: &Path, out: &mut dyn Write) -> Result<()> {
    let rep = journal::compare(fs, run, other)?;
    writeln!(
        out,
        "{}: OK, {} files, {} bytes match the manifest of {} ({}){}",
        escape_control(&other.to_string_lossy()),
        rep.files,
        rep.bytes,
        escape_control(&run.to_string_lossy()),
        rep.manifest_sha256,
        if rep.incomplete {
            "; note: this run is not complete yet"
        } else {
            ""
        }
    )?;
    Ok(())
}

/// `verify <run> [--source] [--out <folder>]`: re-hash a destination run
/// against its manifest. The receipt goes into the run folder, or into
/// `receipt_dir` when given.
///
/// Implements: SRS-VER-003, SRS-VER-004, SRS-VER-006
///
/// # Errors
/// [`Error::Integrity`] on any difference; [`Error::Config`] for a
/// `receipt_dir` inside the run.
pub fn verify_run(
    fs: &dyn Fs,
    run: &Path,
    source: bool,
    receipt_dir: Option<&Path>,
    out: &mut dyn Write,
) -> Result<()> {
    let rep = journal::verify_into(fs, run, source, receipt_dir)?;
    writeln!(
        out,
        "{}: OK, {} files, {} bytes match manifest {}{}{}",
        escape_control(&run.to_string_lossy()),
        rep.files,
        rep.bytes,
        rep.manifest_sha256,
        if rep.source_checked {
            "; source matches too"
        } else {
            ""
        },
        receipt_dir
            .map(|d| format!(
                "; {} written to {}",
                journal::VERIFIED,
                escape_control(&d.to_string_lossy())
            ))
            .unwrap_or_default()
    )?;
    Ok(())
}

/// `watch [--until-idle]`: the offload daemon.
///
/// Takes the state folder lock, logs the version, the effective settings
/// and (on the first check) the destination's mount, then runs the
/// controller until stopped. SIGHUP re-reads `rate_limit`. The journal is
/// consistent at every moment, so stopping the process (SIGTERM, SIGKILL,
/// power loss) is always safe; the next start resumes.
///
/// Running as root is logged as a warning: the service is meant to run as
/// its own user.
///
/// Implements: SRS-RES-007, SRS-PAR-001, SRS-RES-006, SRS-RATE-003, SRS-DEP-001
///
/// # Errors
/// [`Error::Config`] or [`Error::Guard`] at start-up, [`Error::RestartNeeded`]
/// when every worker is stalled, [`Error::Failed`] with `until_idle`.
pub fn watch(
    config_path: &Path,
    fs: std::sync::Arc<dyn Fs>,
    mountinfo: Option<&Path>,
    until_idle: bool,
) -> Result<()> {
    let loaded = config::load(config_path, &*fs)?;
    for w in &loaded.warnings {
        log::warn!("{w}");
    }
    let cfg = loaded.config;
    if guard::process_ids().is_some_and(|(uid, _)| uid == 0) {
        log::warn!(
            "running as root: run the service as a dedicated user that owns the files on the \
             share (see the deployment guide)"
        );
    }
    let _lock = sched::lock::InstanceLock::acquire(&*fs, &cfg.state_dir.resolved)?;
    let guard = std::sync::Arc::new(guard_for(&cfg, mountinfo));
    log::info!(
        "ont-offload {} watching {} -> {}; effective configuration from {}:\n{}",
        env!("CARGO_PKG_VERSION"),
        cfg.sources
            .iter()
            .map(|s| escape_control(&s.root.resolved.to_string_lossy()))
            .collect::<Vec<_>>()
            .join(", "),
        escape_control(&cfg.dest_root.resolved.to_string_lossy()),
        escape_control(&config_path.to_string_lossy()),
        cfg.summary().trim_end()
    );
    // Rescan at least twice per settle window, at most every 10 s.
    let scan_every = (cfg.transfer.settle / 2).clamp(
        std::time::Duration::from_secs(1),
        std::time::Duration::from_secs(10),
    );
    let opts = sched::watch::Options {
        until_idle,
        scan_every,
        tick: scan_every.min(std::time::Duration::from_secs(1)),
        ..sched::watch::Options::default()
    };
    let reload = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    #[cfg(unix)]
    if let Err(e) =
        signal_hook::flag::register(signal_hook::consts::SIGHUP, std::sync::Arc::clone(&reload))
    {
        log::warn!("cannot handle SIGHUP ({e}); changing rate_limit needs a restart");
    }
    let mut w = sched::watch::Watcher::new(
        cfg,
        fs,
        guard,
        std::sync::Arc::new(sched::RealClock::new()),
        opts,
        sched::notify::Notifier::from_env(),
    )?
    .with_reload(config_path, reload);
    w.run()
}

/// `status [--json]`: print the snapshot that `watch` keeps in
/// `state_dir/state.json`. A snapshot older than three intervals (at least
/// 30 s) is flagged as stale: the daemon is not running or is stuck.
///
/// Implements: SRS-STATE-001, SRS-CLI-001
///
/// # Errors
/// [`Error::Config`] for a bad configuration or a missing or unreadable
/// snapshot.
pub fn status(config_path: &Path, fs: &dyn Fs, json: bool, out: &mut dyn Write) -> Result<()> {
    let cfg = config::load(config_path, fs)?.config;
    let dir = &cfg.state_dir.resolved;
    if json {
        let path = dir.join(state::STATE_FILE);
        let bytes = fs.read(&path).map_err(|e| {
            Error::Config(format!(
                "cannot read {}: {e}; is `ont-offload watch` running?",
                escape_control(&path.to_string_lossy())
            ))
        })?;
        out.write_all(&bytes)?;
        return Ok(());
    }
    let snap = state::read_snapshot(fs, dir)
        .map_err(|e| Error::Config(format!("{e}; is `ont-offload watch` running?")))?;
    write!(
        out,
        "{}",
        state::describe(&snap, std::time::SystemTime::now())
    )?;
    Ok(())
}

/// `cleanup [--dry-run] [<run>]`: one cleanup pass by hand.
///
/// Deleting takes the state folder lock, so it cannot run beside `watch`
/// (which runs its own pass every hour). A dry run reports without the
/// lock when `watch` holds it, and then does not add to
/// `cleanup-reports.jsonl`. `now` is the wall-clock time for `delete_after`.
///
/// Implements: SRS-DEL-001, SRS-DEL-006, SRS-CLI-001, SRS-SRC-004
///
/// # Errors
/// [`Error::Config`] when deletion is off and no dry run was asked for, for
/// an unknown run, or when `watch` holds the lock; [`Error::Guard`] when the
/// share is unavailable; [`Error::Failed`] when a run was refused or the
/// pass stopped.
#[allow(clippy::too_many_arguments)]
pub fn cleanup_runs(
    config_path: &Path,
    fs: &dyn Fs,
    mountinfo: Option<&Path>,
    dry_run: bool,
    only: Option<&Path>,
    now: std::time::SystemTime,
    out: &mut dyn Write,
) -> Result<()> {
    let loaded = config::load(config_path, fs)?;
    for w in &loaded.warnings {
        log::warn!("{w}");
    }
    let cfg = &loaded.config;
    let Some(delete) = cleanup::mode(cfg, dry_run) else {
        return Err(Error::Config(
            "cleanup.delete is \"off\": nothing is deleted. Use `cleanup --dry-run` to see what would be, \
             or set cleanup.delete to \"dry-run\" or \"on\""
                .into(),
        ));
    };
    let state_dir = &cfg.state_dir.resolved;
    let lock = match sched::lock::InstanceLock::acquire(fs, state_dir) {
        Ok(l) => Some(l),
        Err(e) if delete => {
            return Err(Error::Config(format!(
                "{e}. `watch` deletes in its own pass every hour; stop it to clean up by hand"
            )));
        }
        Err(_) => {
            log::info!(
                "watch is running; this dry run is not added to {}",
                cleanup::REPORTS
            );
            None
        }
    };
    let only = match only {
        Some(p) => {
            let p = fs.canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
            let id = journal::run_id(&p);
            if !journal::Journal::list(fs, state_dir)?
                .iter()
                .any(|j| j.id == id)
            {
                return Err(Error::Config(format!(
                    "{} has no journal in {}; it was not offloaded from this source",
                    escape_control(&p.to_string_lossy()),
                    escape_control(&state_dir.to_string_lossy())
                )));
            }
            if let Some(src) = cfg.source_index_of(&p).map(|i| &cfg.sources[i]) {
                if !src.cleanup {
                    return Err(Error::Config(format!(
                        "{} belongs to source {}, which never deletes its runs (cleanup = false)",
                        escape_control(&p.to_string_lossy()),
                        src.name
                    )));
                }
            }
            Some(p)
        }
        None => None,
    };
    let guard = guard_for(cfg, mountinfo);
    guard.check(fs)?;
    let clock: std::sync::Arc<dyn sched::Clock> = std::sync::Arc::new(sched::RealClock::new());
    let rate = sched::rate::RateLimiter::new(
        cfg.bandwidth.rate_limit,
        cfg.transfer.chunk_size.max(1 << 20),
        clock,
    );
    let report = cleanup::Pass {
        cfg,
        fs,
        guard: &guard,
        now,
        delete,
        only,
        skip: std::collections::BTreeSet::new(),
        rate: Some(&rate),
        stop: None,
        record: lock.is_some(),
    }
    .run()?;
    drop(lock);
    for r in &report.runs {
        writeln!(
            out,
            "{:<12} {}: {}",
            r.outcome.as_str(),
            r.source,
            escape_control(&r.reason)
        )?;
    }
    writeln!(out, "{}", report.summary())?;
    let bad = report.count(cleanup::Outcome::Refused) + report.count(cleanup::Outcome::Stopped);
    if bad > 0 || report.stopped.is_some() {
        Err(Error::Failed(bad.max(1)))
    } else {
        Ok(())
    }
}

/// `bench`: measure the share and suggest settings.
///
/// Implements: SRS-PAR-002
///
/// # Errors
/// As [`bench::run`].
#[allow(clippy::too_many_arguments)]
pub fn bench_share(
    config_path: &Path,
    fs: &dyn Fs,
    mountinfo: Option<&Path>,
    size: u64,
    max_streams: usize,
    chunks: bool,
    out: &mut dyn Write,
) -> Result<()> {
    let cfg = config::load(config_path, fs)?.config;
    let guard = guard_for(&cfg, mountinfo);
    let opts = bench::BenchOptions {
        size,
        max_streams,
        chunk_size: cfg.transfer.chunk_size,
        chunks,
    };
    bench::run(
        fs,
        &guard,
        &cfg.state_dir.resolved,
        &opts,
        cfg.transfer.min_free,
        out,
    )?;
    Ok(())
}

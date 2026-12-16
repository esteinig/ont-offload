// SPDX-License-Identifier: AGPL-3.0-or-later
//! `verify`: re-hash a destination run against its manifest and, only when
//! everything matches, write the `VERIFIED.json` receipt (into the run
//! folder, or into another folder with `--out`).

use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::copy::{hash_file, is_temp_name};
use crate::error::{Error, Result};
use crate::fsio::{FileKind, Fs};
use crate::logging::escape_control;

use super::{COMPLETE, MANIFEST, RESERVED_NAMES, RUN_JSON, VERIFIED, parse_manifest, sha256_hex};

/// Outcome of [`verify`].
#[derive(Debug, Clone, Default, Serialize)]
pub struct VerifyReport {
    /// Destination run folder.
    pub run: String,
    /// Files in the manifest.
    pub files: usize,
    /// Bytes hashed.
    pub bytes: u64,
    /// SHA-256 of the manifest.
    pub manifest_sha256: String,
    /// Missing at the destination.
    pub missing: Vec<String>,
    /// Different content at the destination.
    pub changed: Vec<String>,
    /// At the destination but not in the manifest.
    pub extra: Vec<String>,
    /// Source copy checked too (`--source`), with its differences.
    pub source_checked: bool,
    /// Source files missing or different.
    pub source_mismatch: Vec<String>,
    /// `COMPLETE` was missing.
    pub incomplete: bool,
}

impl VerifyReport {
    /// Everything matches.
    #[must_use]
    pub fn ok(&self) -> bool {
        self.missing.is_empty()
            && self.changed.is_empty()
            && self.extra.is_empty()
            && self.source_mismatch.is_empty()
            && !self.incomplete
    }
}

fn walk(fs: &dyn Fs, root: &Path) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let mut stack: Vec<(PathBuf, String)> = vec![(root.to_path_buf(), String::new())];
    while let Some((d, prefix)) = stack.pop() {
        for e in fs.read_dir(&d)? {
            let name = e.name.to_string_lossy().into_owned();
            let rel = format!("{prefix}{name}");
            if e.kind == FileKind::Dir {
                stack.push((d.join(&e.name), format!("{rel}/")));
            } else if !((prefix.is_empty() && RESERVED_NAMES.contains(&name.as_str()))
                || is_temp_name(&name))
            {
                out.push(rel);
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Re-hash a destination run against its manifest; with `check_source`,
/// also re-hash the source run recorded in `run.json`. Writes
/// `VERIFIED.json` into the run folder only when every check passes.
///
/// Implements: SRS-VER-003, SRS-VER-004
///
/// # Errors
/// [`Error::Integrity`] on any difference (the report is logged first);
/// I/O errors.
pub fn verify(fs: &dyn Fs, run: &Path, check_source: bool) -> Result<VerifyReport> {
    verify_into(fs, run, check_source, None)
}

/// [`verify`], writing `VERIFIED.json` into `receipt_dir` (created if
/// missing) instead of the run folder when it is given. The run folder is
/// then left as it is. A `receipt_dir` inside the run is refused before
/// anything is hashed: the receipt would be an extra file at the next
/// verify. The run folder itself is allowed and is the same as none.
///
/// Implements: SRS-VER-003, SRS-VER-004, SRS-VER-006
///
/// # Errors
/// [`Error::Config`] for a `receipt_dir` inside the run;
/// [`Error::Integrity`] on any difference (the report is logged first);
/// I/O errors.
pub fn verify_into(
    fs: &dyn Fs,
    run: &Path,
    check_source: bool,
    receipt_dir: Option<&Path>,
) -> Result<VerifyReport> {
    let shown = escape_control(&run.to_string_lossy());
    if let Some(dir) = receipt_dir {
        refuse_inside_run(run, dir)?;
    }
    let manifest_bytes = fs
        .read(&run.join(MANIFEST))
        .map_err(|e| Error::Integrity(format!("{shown}: cannot read {MANIFEST}: {e}")))?;
    let manifest = parse_manifest(&String::from_utf8_lossy(&manifest_bytes))?;
    let mut rep = VerifyReport {
        run: run.to_string_lossy().into_owned(),
        files: manifest.len(),
        manifest_sha256: sha256_hex(&manifest_bytes),
        incomplete: fs.symlink_metadata(&run.join(COMPLETE)).is_err(),
        ..VerifyReport::default()
    };
    for (rel, want) in &manifest {
        let p = super::super::run::safe_join(run, Path::new(rel)).map_err(Error::Integrity)?;
        match hash_file(fs, &p, 8 << 20) {
            Ok((len, got)) => {
                rep.bytes += len;
                if got != *want {
                    rep.changed.push(rel.clone());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => rep.missing.push(rel.clone()),
            Err(e) => return Err(e.into()),
        }
    }
    rep.extra = walk(fs, run)?
        .into_iter()
        .filter(|r| !manifest.contains_key(r))
        .collect();

    if check_source {
        rep.source_checked = true;
        let run_json: serde_json::Value = serde_json::from_slice(
            &fs.read(&run.join(RUN_JSON))
                .map_err(|e| Error::Integrity(format!("{shown}: cannot read {RUN_JSON}: {e}")))?,
        )
        .map_err(|e| Error::Integrity(format!("{shown}: {RUN_JSON}: {e}")))?;
        let src = run_json
            .get("source")
            .and_then(|v| v.as_str())
            .ok_or_else(|| Error::Integrity(format!("{shown}: {RUN_JSON} names no source")))?;
        let src = PathBuf::from(src);
        for (rel, want) in &manifest {
            let p = super::super::run::safe_join(&src, Path::new(rel)).map_err(Error::Integrity)?;
            match hash_file(fs, &p, 8 << 20) {
                Ok((_, got)) if got == *want => {}
                Ok(_) | Err(_) => rep.source_mismatch.push(rel.clone()),
            }
        }
    }

    if !rep.ok() {
        for (label, list) in [
            ("missing", &rep.missing),
            ("changed", &rep.changed),
            ("extra", &rep.extra),
            ("source differs", &rep.source_mismatch),
        ] {
            for f in list {
                log::error!("verify {shown}: {label}: {}", escape_control(f));
            }
        }
        if rep.incomplete {
            log::error!("verify {shown}: {COMPLETE} is missing; the run was not finished");
        }
        return Err(Error::Integrity(format!(
            "{shown}: {} missing, {} changed, {} extra{}{}",
            rep.missing.len(),
            rep.changed.len(),
            rep.extra.len(),
            if rep.source_checked {
                format!(", {} differ at the source", rep.source_mismatch.len())
            } else {
                String::new()
            },
            if rep.incomplete { ", not complete" } else { "" }
        )));
    }

    let dir = receipt_dir.unwrap_or(run);
    write_receipt(fs, &rep, dir)?;
    log::info!(
        "verify {shown}: OK, {} files, {} bytes; {VERIFIED} written to {}",
        rep.files,
        rep.bytes,
        escape_control(&dir.to_string_lossy())
    );
    Ok(rep)
}

/// Refuse a receipt folder strictly inside the run: the receipt would be
/// an extra file at the next verify. The run folder itself is fine.
fn refuse_inside_run(run: &Path, dir: &Path) -> Result<()> {
    let (r, d) = (std::path::absolute(run)?, std::path::absolute(dir)?);
    if d != r && d.starts_with(&r) {
        return Err(Error::Config(format!(
            "verify {}: --out {} is inside the run; {VERIFIED} would be an extra file there",
            escape_control(&run.to_string_lossy()),
            escape_control(&dir.to_string_lossy())
        )));
    }
    Ok(())
}

/// Write the `VERIFIED.json` receipt of `rep` into `dir`, creating `dir`
/// if it is missing.
fn write_receipt(fs: &dyn Fs, rep: &VerifyReport, dir: &Path) -> Result<()> {
    let receipt = serde_json::json!({
        "result": "ok",
        "tool": "ont-offload",
        "version": env!("CARGO_PKG_VERSION"),
        "verified_at": super::now_rfc3339(),
        "host": super::host_name(fs),
        "run": rep.run,
        "manifest_sha256": rep.manifest_sha256,
        "files": rep.files,
        "bytes": rep.bytes,
        "source_checked": rep.source_checked,
    });
    let text = serde_json::to_string_pretty(&receipt).unwrap_or_default() + "\n";
    fs.create_dir_all(dir)?;
    super::write_atomic(fs, dir, VERIFIED, text.as_bytes())
}

/// Compare another copy of a run (the legacy service's, during a parallel
/// run) with this run's manifest: every manifest file is hashed in `other`
/// and files there that the manifest does not list are reported. Reads
/// only; nothing is written in either folder.
///
/// Implements: SRS-VER-005
///
/// # Errors
/// [`Error::Integrity`] when `other` is missing, lacks or differs in any
/// file, or holds files the manifest does not list; I/O errors.
pub fn compare(fs: &dyn Fs, run: &Path, other: &Path) -> Result<VerifyReport> {
    let shown = escape_control(&run.to_string_lossy());
    let theirs = escape_control(&other.to_string_lossy());
    let manifest_bytes = fs
        .read(&run.join(MANIFEST))
        .map_err(|e| Error::Integrity(format!("{shown}: cannot read {MANIFEST}: {e}")))?;
    let manifest = parse_manifest(&String::from_utf8_lossy(&manifest_bytes))?;
    fs.metadata(other)
        .map_err(|e| Error::Integrity(format!("{theirs}: {e}")))?;
    let mut rep = VerifyReport {
        run: other.to_string_lossy().into_owned(),
        files: manifest.len(),
        manifest_sha256: sha256_hex(&manifest_bytes),
        incomplete: fs.symlink_metadata(&run.join(COMPLETE)).is_err(),
        ..VerifyReport::default()
    };
    for (rel, want) in &manifest {
        let p = super::super::run::safe_join(other, Path::new(rel)).map_err(Error::Integrity)?;
        match hash_file(fs, &p, 8 << 20) {
            Ok((len, got)) => {
                rep.bytes += len;
                if got != *want {
                    rep.changed.push(rel.clone());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => rep.missing.push(rel.clone()),
            Err(e) => return Err(e.into()),
        }
    }
    rep.extra = walk(fs, other)?
        .into_iter()
        .filter(|r| !manifest.contains_key(r))
        .collect();
    if !rep.ok() {
        for (label, list) in [
            ("missing there", &rep.missing),
            ("differs there", &rep.changed),
            ("only there", &rep.extra),
        ] {
            for f in list {
                log::error!("compare {theirs}: {label}: {}", escape_control(f));
            }
        }
        return Err(Error::Integrity(format!(
            "{theirs} against the manifest of {shown}: {} missing, {} differ, {} not in the manifest{}",
            rep.missing.len(),
            rep.changed.len(),
            rep.extra.len(),
            if rep.incomplete {
                format!("; {shown} is not complete")
            } else {
                String::new()
            }
        )));
    }
    Ok(rep)
}

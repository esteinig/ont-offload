// SPDX-License-Identifier: AGPL-3.0-or-later
//! Retry requests: `ont-offload retry` asks a running `watch` to try the
//! failed files of a run (or of every run) again, without a restart.
//!
//! A request is a small JSON file in `state_dir/requests/`, written
//! atomically. The daemon reads the folder at every step, clears the
//! failures the request names, writes an answer next to it and removes the
//! request. The command waits a short time for the answer and prints it.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::fsio::{FileKind, Fs};
use crate::journal::write_atomic;
use crate::logging::escape_control;

/// Folder of `state_dir` that holds retry requests and their answers.
pub const REQUESTS: &str = "requests";

const PREFIX: &str = "retry-";
const ANSWER: &str = ".answer.json";
const REQUEST: &str = ".json";

/// Answers nobody collected are removed after this long.
pub const ANSWER_TTL: Duration = Duration::from_secs(24 * 3600);

/// A retry request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    /// The run: its source folder, its path below the source root, or its
    /// folder name. `None` asks for every run.
    pub run: Option<String>,
    /// When the request was made (RFC 3339).
    pub requested_at: String,
    /// Who made it (`$SUDO_USER`, else `$USER`), for the event record.
    pub user: Option<String>,
}

/// The daemon's answer to a [`Request`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Answer {
    /// Runs the request matched (path below the source root).
    pub runs: Vec<String>,
    /// Failed files that are queued again.
    pub files: usize,
    /// Runs that had failed as a whole (claim, withdraw, finalise) and are
    /// tried again.
    pub runs_failed: usize,
    /// When the daemon handled the request (RFC 3339).
    pub answered_at: String,
}

/// A request found in the folder.
#[derive(Debug)]
pub struct Pending {
    /// Its id (the part of the file name between `retry-` and `.json`).
    pub id: String,
    /// The request, or why it cannot be read.
    pub request: std::result::Result<Request, String>,
}

fn dir(state_dir: &Path) -> PathBuf {
    state_dir.join(REQUESTS)
}

fn new_id() -> String {
    let t = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    format!(
        "{}-{:x}-{:x}",
        t.as_secs(),
        t.subsec_nanos(),
        std::process::id()
    )
}

/// Write a request; returns its id.
///
/// Implements: SRS-RES-011
///
/// # Errors
/// I/O errors (typically: no write access to `state_dir`).
pub fn submit(fs: &dyn Fs, state_dir: &Path, req: &Request) -> Result<String> {
    let d = dir(state_dir);
    fs.create_dir_all(&d)?;
    let id = new_id();
    let text = serde_json::to_string_pretty(req).unwrap_or_default() + "\n";
    write_atomic(fs, &d, &format!("{PREFIX}{id}{REQUEST}"), text.as_bytes())?;
    Ok(id)
}

/// Requests waiting for the daemon, oldest first. A missing folder is no
/// requests.
///
/// # Errors
/// I/O errors other than a missing folder.
pub fn pending(fs: &dyn Fs, state_dir: &Path) -> Result<Vec<Pending>> {
    let d = dir(state_dir);
    let entries = match fs.read_dir(&d) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut out = Vec::new();
    for e in entries {
        if e.kind != FileKind::File {
            continue;
        }
        let name = e.name.to_string_lossy();
        let Some(id) = name
            .strip_prefix(PREFIX)
            .filter(|n| !n.ends_with(ANSWER))
            .and_then(|n| n.strip_suffix(REQUEST))
        else {
            continue;
        };
        let request = fs
            .read(&d.join(&e.name))
            .map_err(|e| e.to_string())
            .and_then(|b| serde_json::from_slice::<Request>(&b).map_err(|e| e.to_string()));
        out.push(Pending {
            id: id.to_owned(),
            request,
        });
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(out)
}

/// Write the answer to request `id` and remove the request.
///
/// # Errors
/// I/O errors.
pub fn answer(fs: &dyn Fs, state_dir: &Path, id: &str, ans: &Answer) -> Result<()> {
    let d = dir(state_dir);
    let text = serde_json::to_string_pretty(ans).unwrap_or_default() + "\n";
    write_atomic(fs, &d, &format!("{PREFIX}{id}{ANSWER}"), text.as_bytes())?;
    remove(fs, &d.join(format!("{PREFIX}{id}{REQUEST}")))
}

/// Remove request `id` without an answer (it could not be read).
///
/// # Errors
/// I/O errors.
pub fn drop_request(fs: &dyn Fs, state_dir: &Path, id: &str) -> Result<()> {
    remove(fs, &dir(state_dir).join(format!("{PREFIX}{id}{REQUEST}")))
}

fn remove(fs: &dyn Fs, p: &Path) -> Result<()> {
    match fs.remove_file(p) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// Take the answer to request `id` if it is there (the file is removed).
///
/// # Errors
/// I/O errors other than a missing answer; an answer that does not parse.
pub fn take_answer(fs: &dyn Fs, state_dir: &Path, id: &str) -> Result<Option<Answer>> {
    let p = dir(state_dir).join(format!("{PREFIX}{id}{ANSWER}"));
    let bytes = match fs.read(&p) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let ans = serde_json::from_slice(&bytes)
        .map_err(|e| Error::Config(format!("{}: {e}", escape_control(&p.to_string_lossy()))))?;
    remove(fs, &p)?;
    Ok(Some(ans))
}

/// Remove answers older than [`ANSWER_TTL`] (their command gave up waiting).
pub fn expire_answers(fs: &dyn Fs, state_dir: &Path, now: SystemTime) {
    let d = dir(state_dir);
    let Ok(entries) = fs.read_dir(&d) else {
        return;
    };
    for e in entries {
        let name = e.name.to_string_lossy();
        if !(name.starts_with(PREFIX) && name.ends_with(ANSWER)) {
            continue;
        }
        let p = d.join(&e.name);
        let old = fs
            .metadata(&p)
            .ok()
            .and_then(|m| m.modified)
            .and_then(|t| now.duration_since(t).ok())
            .is_some_and(|age| age >= ANSWER_TTL);
        if old {
            let _ = fs.remove_file(&p);
        }
    }
}

/// Whether a request for `wanted` names this run: its source folder, its
/// path below the source root, or its folder name.
#[must_use]
pub fn matches(wanted: Option<&str>, path: &Path, rel: &str) -> bool {
    let Some(w) = wanted else {
        return true;
    };
    let w = w.trim_end_matches('/');
    Path::new(w) == path || w == rel || path.file_name().is_some_and(|n| n.to_string_lossy() == w)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fsio::RealFs;

    /// Verifies: SRS-RES-011
    #[test]
    fn requests_are_listed_answered_and_expired() {
        let dir = tempfile::tempdir().unwrap();
        let fs = RealFs;
        assert!(pending(&fs, dir.path()).unwrap().is_empty());
        let req = Request {
            run: Some("exp/s/run".into()),
            requested_at: "2026-12-20T00:00:00Z".into(),
            user: None,
        };
        let id = submit(&fs, dir.path(), &req).unwrap();
        let p = pending(&fs, dir.path()).unwrap();
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].id, id);
        assert_eq!(p[0].request.as_ref().unwrap(), &req);
        assert!(take_answer(&fs, dir.path(), &id).unwrap().is_none());
        let ans = Answer {
            runs: vec!["exp/s/run".into()],
            files: 2,
            runs_failed: 0,
            answered_at: "2026-12-20T00:00:01Z".into(),
        };
        answer(&fs, dir.path(), &id, &ans).unwrap();
        // The answer is not a request.
        assert!(pending(&fs, dir.path()).unwrap().is_empty());
        assert_eq!(
            take_answer(&fs, dir.path(), &id).unwrap(),
            Some(ans.clone())
        );
        assert!(take_answer(&fs, dir.path(), &id).unwrap().is_none());
        // An answer nobody collected is removed after a day.
        answer(&fs, dir.path(), "old", &ans).unwrap();
        expire_answers(&fs, dir.path(), SystemTime::now());
        assert!(
            dir.path()
                .join(REQUESTS)
                .join("retry-old.answer.json")
                .exists()
        );
        expire_answers(&fs, dir.path(), SystemTime::now() + ANSWER_TTL);
        assert!(
            !dir.path()
                .join(REQUESTS)
                .join("retry-old.answer.json")
                .exists()
        );
    }

    /// Verifies: SRS-RES-011
    #[test]
    fn a_run_is_named_by_its_folder_path_or_name() {
        let path = Path::new("/data/exp/s/20261220_RUN");
        let rel = "exp/s/20261220_RUN";
        for w in [
            None,
            Some("/data/exp/s/20261220_RUN"),
            Some("/data/exp/s/20261220_RUN/"),
            Some("exp/s/20261220_RUN"),
            Some("20261220_RUN"),
        ] {
            assert!(matches(w, path, rel), "{w:?}");
        }
        for w in ["exp/s", "20261220", "/data/exp/s/OTHER"] {
            assert!(!matches(Some(w), path, rel), "{w}");
        }
    }
}

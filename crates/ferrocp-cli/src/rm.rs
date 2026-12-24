//! Parallel file/directory removal (`ferrocp rm`).
//!
//! Designed as a high-throughput NTFS/APFS/ext4 cleanup data plane that
//! deletes files concurrently across a bounded worker pool, removes emptied
//! directories bottom-up, safely skips symlinks / Windows reparse points and
//! busy handles, and emits `ferrocp.rm.v1` JSON for orchestrators such as
//! `assay gc apply`.

use anyhow::Result;
use chrono::{DateTime, Utc};
use console::style;
use serde::Serialize;
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Instant, SystemTime};

/// Schema identifier emitted by `ferrocp rm --json`.
pub const RM_SCHEMA_V1: &str = "ferrocp.rm.v1";

/// Options controlling a `ferrocp rm` invocation.
#[derive(Debug, Clone)]
pub struct RmOptions {
    pub path: PathBuf,
    pub threads: usize,
    pub dry_run: bool,
    pub keep_root: bool,
    pub json: bool,
}

/// Summary report emitted by `ferrocp rm --json`.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct RmReport {
    pub schema: &'static str,
    pub target: PathBuf,
    pub generated_at: String,
    pub elapsed_ms: u64,
    pub threads: usize,
    pub dry_run: bool,
    pub removed_files: u64,
    pub removed_dirs: u64,
    pub reclaimed_bytes: u64,
    pub skipped_busy: u64,
    pub skipped_symlinks: u64,
    pub errors: u64,
}

#[cfg(windows)]
fn is_reparse_point(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    meta.file_type().is_symlink() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

#[cfg(not(windows))]
fn is_reparse_point(meta: &fs::Metadata) -> bool {
    meta.file_type().is_symlink()
}

fn is_busy_error(err: &std::io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(5) | Some(32) | Some(145) | Some(16) | Some(26)
    ) || matches!(err.kind(), std::io::ErrorKind::PermissionDenied)
}

fn remove_file_best_effort(path: &Path) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(first_err) if first_err.kind() == std::io::ErrorKind::PermissionDenied => {
            if let Ok(meta) = fs::symlink_metadata(path) {
                let mut perms = meta.permissions();
                if perms.readonly() {
                    #[allow(clippy::permissions_set_readonly_false)]
                    perms.set_readonly(false);
                    let _ = fs::set_permissions(path, perms);
                    return fs::remove_file(path);
                }
            }
            Err(first_err)
        }
        Err(e) => Err(e),
    }
}

/// Remove `opts.path` (or only its contents when `opts.keep_root` is true)
/// using parallel file deletion and bottom-up directory cleanup.
pub fn remove_path(opts: &RmOptions) -> Result<RmReport> {
    let start = Instant::now();
    let threads = opts.threads.max(1);
    let mut files: Vec<(PathBuf, u64)> = Vec::new();
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut skipped_symlinks: u64 = 0;
    let mut scan_errors: u64 = 0;

    let root_meta = match fs::symlink_metadata(&opts.path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(RmReport {
                schema: RM_SCHEMA_V1,
                target: opts.path.clone(),
                generated_at: DateTime::<Utc>::from(SystemTime::now()).to_rfc3339(),
                elapsed_ms: start.elapsed().as_millis() as u64,
                threads,
                dry_run: opts.dry_run,
                removed_files: 0,
                removed_dirs: 0,
                reclaimed_bytes: 0,
                skipped_busy: 0,
                skipped_symlinks: 0,
                errors: 0,
            });
        }
        Err(_) => {
            return Ok(RmReport {
                schema: RM_SCHEMA_V1,
                target: opts.path.clone(),
                generated_at: DateTime::<Utc>::from(SystemTime::now()).to_rfc3339(),
                elapsed_ms: start.elapsed().as_millis() as u64,
                threads,
                dry_run: opts.dry_run,
                removed_files: 0,
                removed_dirs: 0,
                reclaimed_bytes: 0,
                skipped_busy: 0,
                skipped_symlinks: 0,
                errors: 1,
            });
        }
    };

    if is_reparse_point(&root_meta) {
        skipped_symlinks = 1;
        return Ok(RmReport {
            schema: RM_SCHEMA_V1,
            target: opts.path.clone(),
            generated_at: DateTime::<Utc>::from(SystemTime::now()).to_rfc3339(),
            elapsed_ms: start.elapsed().as_millis() as u64,
            threads,
            dry_run: opts.dry_run,
            removed_files: 0,
            removed_dirs: 0,
            reclaimed_bytes: 0,
            skipped_busy: 0,
            skipped_symlinks,
            errors: 0,
        });
    }

    if root_meta.is_file() {
        files.push((opts.path.clone(), root_meta.len()));
    } else {
        let mut queue = VecDeque::new();
        queue.push_back(opts.path.clone());
        while let Some(dir) = queue.pop_front() {
            if !opts.keep_root || dir != opts.path {
                dirs.push(dir.clone());
            }
            let iter = match fs::read_dir(&dir) {
                Ok(it) => it,
                Err(_) => {
                    scan_errors += 1;
                    continue;
                }
            };
            for item in iter {
                let entry = match item {
                    Ok(e) => e,
                    Err(_) => {
                        scan_errors += 1;
                        continue;
                    }
                };
                let p = entry.path();
                let meta = match fs::symlink_metadata(&p) {
                    Ok(m) => m,
                    Err(_) => {
                        scan_errors += 1;
                        continue;
                    }
                };
                if is_reparse_point(&meta) {
                    skipped_symlinks += 1;
                    continue;
                }
                if meta.is_dir() {
                    queue.push_back(p);
                } else if meta.is_file() {
                    files.push((p, meta.len()));
                }
            }
        }
    }

    let removed_files = Arc::new(AtomicU64::new(0));
    let reclaimed_bytes = Arc::new(AtomicU64::new(0));
    let skipped_busy = Arc::new(AtomicU64::new(0));
    let errors = Arc::new(AtomicU64::new(scan_errors));

    if opts.dry_run {
        let total_files = files.len() as u64;
        let total_bytes = files
            .iter()
            .map(|(_, s)| *s)
            .fold(0u64, u64::saturating_add);
        return Ok(RmReport {
            schema: RM_SCHEMA_V1,
            target: opts.path.clone(),
            generated_at: DateTime::<Utc>::from(SystemTime::now()).to_rfc3339(),
            elapsed_ms: start.elapsed().as_millis() as u64,
            threads,
            dry_run: true,
            removed_files: total_files,
            removed_dirs: dirs.len() as u64,
            reclaimed_bytes: total_bytes,
            skipped_busy: 0,
            skipped_symlinks,
            errors: scan_errors,
        });
    }

    let work = Arc::new(Mutex::new(files));
    let worker_count = threads.min(work.lock().expect("rm queue").len().max(1));
    let mut handles = Vec::with_capacity(worker_count);
    for _ in 0..worker_count {
        let work = Arc::clone(&work);
        let removed_files = Arc::clone(&removed_files);
        let reclaimed_bytes = Arc::clone(&reclaimed_bytes);
        let skipped_busy = Arc::clone(&skipped_busy);
        let errors = Arc::clone(&errors);
        handles.push(thread::spawn(move || loop {
            let next = {
                let mut q = work.lock().expect("rm queue lock poisoned");
                q.pop()
            };
            let Some((path, size)) = next else {
                break;
            };
            match remove_file_best_effort(&path) {
                Ok(()) => {
                    removed_files.fetch_add(1, Ordering::Relaxed);
                    reclaimed_bytes.fetch_add(size, Ordering::Relaxed);
                }
                Err(e) if is_busy_error(&e) => {
                    skipped_busy.fetch_add(1, Ordering::Relaxed);
                }
                Err(_) => {
                    errors.fetch_add(1, Ordering::Relaxed);
                }
            }
        }));
    }
    for h in handles {
        let _ = h.join();
    }

    // Remove emptied directories bottom-up (deepest paths first).
    dirs.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    let mut removed_dirs: u64 = 0;
    for dir in dirs {
        match fs::remove_dir(&dir) {
            Ok(()) => removed_dirs += 1,
            Err(e) if is_busy_error(&e) => {
                skipped_busy.fetch_add(1, Ordering::Relaxed);
            }
            Err(_) => {
                // Non-empty because a busy file or symlink remained inside.
            }
        }
    }

    Ok(RmReport {
        schema: RM_SCHEMA_V1,
        target: opts.path.clone(),
        generated_at: DateTime::<Utc>::from(SystemTime::now()).to_rfc3339(),
        elapsed_ms: start.elapsed().as_millis() as u64,
        threads: worker_count,
        dry_run: false,
        removed_files: removed_files.load(Ordering::Relaxed),
        removed_dirs,
        reclaimed_bytes: reclaimed_bytes.load(Ordering::Relaxed),
        skipped_busy: skipped_busy.load(Ordering::Relaxed),
        skipped_symlinks,
        errors: errors.load(Ordering::Relaxed),
    })
}

/// CLI handler for `ferrocp rm`.
pub async fn rm_command(opts: RmOptions) -> Result<()> {
    let report = remove_path(&opts)?;
    if opts.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    let verb = if report.dry_run {
        "Would remove"
    } else {
        "Removed"
    };
    println!(
        "{} {:.2} GB ({} files, {} dirs) from {} in {} ms ({} threads, skipped_busy={}, skipped_symlinks={}, errors={})",
        style(verb).cyan().bold(),
        report.reclaimed_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
        report.removed_files,
        report.removed_dirs,
        report.target.display(),
        report.elapsed_ms,
        report.threads,
        report.skipped_busy,
        report.skipped_symlinks,
        report.errors
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Write;
    use tempfile::tempdir;

    fn write_file(path: &Path, bytes: usize) {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        let mut f = File::create(path).unwrap();
        f.write_all(&vec![b'a'; bytes]).unwrap();
    }

    #[test]
    fn rm_dry_run_preserves_files_and_reports_totals() {
        let tmp = tempdir().unwrap();
        write_file(&tmp.path().join("a/b/one.bin"), 2048);
        write_file(&tmp.path().join("two.bin"), 1024);

        let report = remove_path(&RmOptions {
            path: tmp.path().to_path_buf(),
            threads: 4,
            dry_run: true,
            keep_root: true,
            json: true,
        })
        .unwrap();

        assert_eq!(report.schema, RM_SCHEMA_V1);
        assert!(report.dry_run);
        assert_eq!(report.removed_files, 2);
        assert_eq!(report.reclaimed_bytes, 3072);
        assert!(tmp.path().join("a/b/one.bin").exists());
    }

    #[test]
    fn rm_deletes_tree_in_parallel_and_can_keep_root() {
        let tmp = tempdir().unwrap();
        for i in 0..20 {
            write_file(&tmp.path().join(format!("sub/{}/f{i}.bin", i % 4)), 512);
        }

        let report = remove_path(&RmOptions {
            path: tmp.path().to_path_buf(),
            threads: 4,
            dry_run: false,
            keep_root: true,
            json: false,
        })
        .unwrap();

        assert_eq!(report.removed_files, 20);
        assert_eq!(report.reclaimed_bytes, 20 * 512);
        assert_eq!(report.errors, 0);
        assert!(tmp.path().exists());
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 0);
    }

    #[test]
    fn rm_missing_path_is_a_clean_noop() {
        let tmp = tempdir().unwrap();
        let missing = tmp.path().join("nope");
        let report = remove_path(&RmOptions {
            path: missing,
            threads: 2,
            dry_run: false,
            keep_root: false,
            json: true,
        })
        .unwrap();

        assert_eq!(report.removed_files, 0);
        assert_eq!(report.removed_dirs, 0);
        assert_eq!(report.errors, 0);
    }
}

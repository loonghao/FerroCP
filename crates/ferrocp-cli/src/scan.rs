//! Parallel directory size and age scanner (`ferrocp scan`).
//!
//! Designed as both a fast human-readable disk usage analyzer and a
//! machine-readable data-plane interface (`ferrocp.scan.v1`) consumable by
//! external GC orchestrators such as `assay gc`.

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use console::style;
use serde::Serialize;
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// Schema identifier emitted by `ferrocp scan --json`.
pub const SCAN_SCHEMA_V1: &str = "ferrocp.scan.v1";

/// Default per-entry filesystem visit budget so huge cache trees stay bounded.
pub const DEFAULT_MAX_ENTRIES_PER_ITEM: u64 = 500_000;

/// Options controlling a `ferrocp scan` run.
#[derive(Debug, Clone)]
pub struct ScanOptions {
    pub path: PathBuf,
    pub top: usize,
    pub min_size_mb: u64,
    pub threads: usize,
    pub max_entries: u64,
    pub json: bool,
    pub skip_names: Vec<String>,
}

/// One ranked immediate child entry produced by `ferrocp scan`.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ScanEntry {
    pub path: PathBuf,
    pub name: String,
    pub kind: &'static str,
    pub size_bytes: u64,
    pub size_gb: f64,
    pub file_count: u64,
    pub newest_mtime_epoch_secs: Option<u64>,
    pub age_hours: Option<f64>,
    pub truncated: bool,
    pub skipped_errors: u64,
}

/// Full JSON report emitted by `ferrocp scan --json`.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ScanReport {
    pub schema: &'static str,
    pub root: PathBuf,
    pub generated_at: String,
    pub elapsed_ms: u64,
    pub threads: usize,
    pub max_entries_per_entry: u64,
    pub entries: Vec<ScanEntry>,
    pub total_bytes: u64,
    pub total_files: u64,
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

fn epoch_secs(t: SystemTime) -> Option<u64> {
    t.duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs())
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// Measure one immediate child (file or directory tree) iteratively without
/// following symlinks or Windows reparse points.
fn measure_child(path: &Path, max_entries: u64, now_secs: u64) -> ScanEntry {
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned());

    let root_meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(_) => {
            return ScanEntry {
                path: path.to_path_buf(),
                name,
                kind: "unreadable",
                size_bytes: 0,
                size_gb: 0.0,
                file_count: 0,
                newest_mtime_epoch_secs: None,
                age_hours: None,
                truncated: false,
                skipped_errors: 1,
            };
        }
    };

    if is_reparse_point(&root_meta) {
        return ScanEntry {
            path: path.to_path_buf(),
            name,
            kind: "symlink",
            size_bytes: 0,
            size_gb: 0.0,
            file_count: 0,
            newest_mtime_epoch_secs: root_meta.modified().ok().and_then(epoch_secs),
            age_hours: None,
            truncated: false,
            skipped_errors: 0,
        };
    }

    if root_meta.is_file() {
        let size_bytes = root_meta.len();
        let mtime = root_meta.modified().ok().and_then(epoch_secs);
        let age_hours = mtime.map(|m| round2(now_secs.saturating_sub(m) as f64 / 3600.0));
        return ScanEntry {
            path: path.to_path_buf(),
            name,
            kind: "file",
            size_bytes,
            size_gb: round2(size_bytes as f64 / (1024.0 * 1024.0 * 1024.0)),
            file_count: 1,
            newest_mtime_epoch_secs: mtime,
            age_hours,
            truncated: false,
            skipped_errors: 0,
        };
    }

    let mut size_bytes: u64 = 0;
    let mut file_count: u64 = 0;
    let mut visited: u64 = 0;
    let mut skipped_errors: u64 = 0;
    let mut newest_mtime: Option<u64> = root_meta.modified().ok().and_then(epoch_secs);
    let mut truncated = false;
    let mut queue = VecDeque::new();
    queue.push_back(path.to_path_buf());

    while let Some(dir) = queue.pop_front() {
        let iter = match fs::read_dir(&dir) {
            Ok(it) => it,
            Err(_) => {
                skipped_errors += 1;
                continue;
            }
        };
        for item in iter {
            if max_entries > 0 && visited >= max_entries {
                truncated = true;
                break;
            }
            visited += 1;
            let entry = match item {
                Ok(e) => e,
                Err(_) => {
                    skipped_errors += 1;
                    continue;
                }
            };
            let entry_meta = match entry.metadata() {
                Ok(m) => m,
                Err(_) => {
                    skipped_errors += 1;
                    continue;
                }
            };
            if is_reparse_point(&entry_meta) {
                continue;
            }
            if entry_meta.is_dir() {
                queue.push_back(entry.path());
            } else if entry_meta.is_file() {
                size_bytes = size_bytes.saturating_add(entry_meta.len());
                file_count = file_count.saturating_add(1);
                if let Some(m) = entry_meta.modified().ok().and_then(epoch_secs) {
                    newest_mtime = Some(newest_mtime.map_or(m, |cur| cur.max(m)));
                }
            }
        }
        if truncated {
            break;
        }
    }

    let age_hours = newest_mtime.map(|m| round2(now_secs.saturating_sub(m) as f64 / 3600.0));
    ScanEntry {
        path: path.to_path_buf(),
        name,
        kind: "dir",
        size_bytes,
        size_gb: round2(size_bytes as f64 / (1024.0 * 1024.0 * 1024.0)),
        file_count,
        newest_mtime_epoch_secs: newest_mtime,
        age_hours,
        truncated,
        skipped_errors,
    }
}

/// Run a parallel directory usage scan over immediate children of `opts.path`.
pub fn scan_directory(opts: &ScanOptions) -> Result<ScanReport> {
    let start = Instant::now();
    let root = opts
        .path
        .canonicalize()
        .unwrap_or_else(|_| opts.path.clone());
    let read = fs::read_dir(&opts.path)
        .with_context(|| format!("cannot read directory '{}'", opts.path.display()))?;

    let skip_lower: Vec<String> = opts.skip_names.iter().map(|s| s.to_lowercase()).collect();
    let mut children = Vec::new();
    let mut root_errors: u64 = 0;

    for entry in read {
        match entry {
            Ok(e) => {
                let name_lower = e.file_name().to_string_lossy().to_lowercase();
                if skip_lower.iter().any(|s| s == &name_lower) {
                    continue;
                }
                children.push(e.path());
            }
            Err(_) => root_errors += 1,
        }
    }

    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let worker_count = opts.threads.max(1).min(children.len().max(1));
    let work = Arc::new(Mutex::new(children));
    let results = Arc::new(Mutex::new(Vec::with_capacity(worker_count * 4)));
    let max_entries = opts.max_entries;

    let mut handles = Vec::with_capacity(worker_count);
    for _ in 0..worker_count {
        let work = Arc::clone(&work);
        let results = Arc::clone(&results);
        handles.push(thread::spawn(move || loop {
            let next = {
                let mut q = work.lock().expect("scan queue lock poisoned");
                q.pop()
            };
            let Some(path) = next else {
                break;
            };
            let measured = measure_child(&path, max_entries, now_secs);
            results
                .lock()
                .expect("scan results lock poisoned")
                .push(measured);
        }));
    }
    for h in handles {
        let _ = h.join();
    }

    let mut all = results
        .lock()
        .expect("scan results lock poisoned")
        .drain(..)
        .collect::<Vec<_>>();
    let total_bytes: u64 = all
        .iter()
        .map(|e| e.size_bytes)
        .fold(0u64, u64::saturating_add);
    let total_files: u64 = all
        .iter()
        .map(|e| e.file_count)
        .fold(0u64, u64::saturating_add);
    let errors: u64 = root_errors + all.iter().map(|e| e.skipped_errors).sum::<u64>();

    let min_bytes = opts.min_size_mb.saturating_mul(1024 * 1024);
    all.retain(|e| e.size_bytes >= min_bytes);
    all.sort_by_key(|e| std::cmp::Reverse(e.size_bytes));
    if opts.top > 0 && all.len() > opts.top {
        all.truncate(opts.top);
    }

    let generated_at: String = DateTime::<Utc>::from(SystemTime::now()).to_rfc3339();
    Ok(ScanReport {
        schema: SCAN_SCHEMA_V1,
        root,
        generated_at,
        elapsed_ms: start.elapsed().as_millis() as u64,
        threads: worker_count,
        max_entries_per_entry: max_entries,
        entries: all,
        total_bytes,
        total_files,
        errors,
    })
}

/// CLI handler for `ferrocp scan`.
pub async fn scan_command(opts: ScanOptions) -> Result<()> {
    let report = scan_directory(&opts)?;
    if opts.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    println!(
        "{} {} ({:.2} GB across {} files, {} ms, {} threads)",
        style("Scan:").cyan().bold(),
        report.root.display(),
        report.total_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
        report.total_files,
        report.elapsed_ms,
        report.threads
    );
    for entry in &report.entries {
        let trunc = if entry.truncated { "+" } else { "" };
        let age = entry
            .age_hours
            .map(|h| format!("{h:.1}h"))
            .unwrap_or_else(|| "-".to_string());
        println!(
            "  {:>8.2} GB{:<1}  {:>9} files  age {:>7}  {}",
            entry.size_gb, trunc, entry.file_count, age, entry.name
        );
    }
    if report.errors > 0 {
        println!(
            "{} {} unreadable entries skipped",
            style("Note:").yellow(),
            report.errors
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Write;
    use tempfile::tempdir;

    fn write_sized(path: &Path, bytes: usize) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let mut f = File::create(path).unwrap();
        f.write_all(&vec![b'x'; bytes]).unwrap();
    }

    #[test]
    fn scan_ranks_children_by_size_and_emits_v1_schema() {
        let tmp = tempdir().unwrap();
        write_sized(&tmp.path().join("big/a.bin"), 4096);
        write_sized(&tmp.path().join("big/nested/b.bin"), 4096);
        write_sized(&tmp.path().join("small/c.bin"), 512);
        write_sized(&tmp.path().join("loose.bin"), 1024);

        let report = scan_directory(&ScanOptions {
            path: tmp.path().to_path_buf(),
            top: 2,
            min_size_mb: 0,
            threads: 4,
            max_entries: 1000,
            json: true,
            skip_names: Vec::new(),
        })
        .unwrap();

        assert_eq!(report.schema, SCAN_SCHEMA_V1);
        assert_eq!(report.total_bytes, 4096 + 4096 + 512 + 1024);
        assert_eq!(report.total_files, 4);
        assert_eq!(report.entries.len(), 2);
        assert_eq!(report.entries[0].name, "big");
        assert_eq!(report.entries[0].size_bytes, 8192);
        assert_eq!(report.entries[0].file_count, 2);
        assert!(!report.entries[0].truncated);
        assert_eq!(report.entries[1].name, "loose.bin");
        assert_eq!(report.entries[1].kind, "file");
    }

    #[test]
    fn scan_respects_max_entries_budget_and_marks_truncated() {
        let tmp = tempdir().unwrap();
        for i in 0..10 {
            write_sized(&tmp.path().join(format!("many/f{i}.bin")), 100);
        }

        let report = scan_directory(&ScanOptions {
            path: tmp.path().to_path_buf(),
            top: 10,
            min_size_mb: 0,
            threads: 2,
            max_entries: 3,
            json: true,
            skip_names: Vec::new(),
        })
        .unwrap();

        assert_eq!(report.entries.len(), 1);
        assert!(report.entries[0].truncated);
        assert!(report.entries[0].file_count < 10);
    }

    #[test]
    fn scan_filters_min_size_and_skip_names() {
        let tmp = tempdir().unwrap();
        write_sized(&tmp.path().join("skipme/a.bin"), 2 * 1024 * 1024);
        write_sized(&tmp.path().join("tiny/b.bin"), 1024);

        let report = scan_directory(&ScanOptions {
            path: tmp.path().to_path_buf(),
            top: 10,
            min_size_mb: 1,
            threads: 2,
            max_entries: 100,
            json: true,
            skip_names: vec!["SKIPME".to_string()],
        })
        .unwrap();

        assert!(report.entries.is_empty());
        assert_eq!(report.total_bytes, 1024);
    }
}

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rayon::prelude::*;
use serde::Serialize;
use walkdir::WalkDir;

use crate::finding::{Finding, Severity};
use crate::manifest::Manifest;
use crate::rules::{scan_file, FileScan, Stats};

/// The result of scanning one crate.
#[derive(Debug, Clone, Serialize)]
pub struct Scan {
    #[serde(rename = "crate")]
    pub name: String,
    pub edition: Option<String>,
    pub ready: bool,
    pub blockers: usize,
    pub reviews: usize,
    pub stats: Stats,
    /// A `thread_local!` needs `const_eval = True` in the crate's rule.
    pub needs_const_eval: bool,
    pub findings: Vec<Finding>,
}

/// Every `.rs` file under the crate's `src/`, sorted so that reports are stable.
pub fn source_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = WalkDir::new(dir.join("src"))
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file())
        .map(walkdir::DirEntry::into_path)
        .filter(|path| path.extension().is_some_and(|e| e == "rs"))
        .collect();
    files.sort();
    files
}

pub fn relative(dir: &Path, path: &Path) -> String {
    path.strip_prefix(dir)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

pub fn scan_crate(manifest: &Manifest) -> Result<Scan> {
    let dir = &manifest.dir;
    let files = source_files(dir);

    // Each file is read, parsed and walked on its own thread. A syntax tree
    // can't cross threads, so only the plain results come back.
    let scans: Vec<FileScan> = files
        .par_iter()
        .map(|path| {
            let source = fs::read_to_string(path)
                .with_context(|| format!("can't read {}", path.display()))?;
            Ok(scan_file(&relative(dir, path), &source))
        })
        .collect::<Result<_>>()?;

    let declared: BTreeSet<&str> = scans
        .iter()
        .flat_map(|scan| scan.declared_macros.iter().map(String::as_str))
        .collect();

    let mut findings = manifest.findings.clone();
    let mut stats = Stats::default();
    let mut needs_const_eval = false;
    for scan in &scans {
        stats.add(&scan.stats);
        needs_const_eval |= scan.needs_const_eval;
        findings.extend(scan.findings.iter().cloned());
        findings.extend(
            scan.pending
                .iter()
                .filter(|(name, _)| !declared.contains(name.as_str()))
                .map(|(_, finding)| finding.clone()),
        );
    }
    findings.sort_by(|a, b| {
        (a.severity, &a.file, a.line, a.rule).cmp(&(b.severity, &b.file, b.line, b.rule))
    });
    findings.dedup();

    let blockers = count(&findings, Severity::Blocker);
    let reviews = count(&findings, Severity::Review);
    Ok(Scan {
        name: manifest.name.clone(),
        edition: manifest.edition.clone(),
        ready: blockers == 0,
        blockers,
        reviews,
        stats,
        needs_const_eval,
        findings,
    })
}

fn count(findings: &[Finding], severity: Severity) -> usize {
    findings.iter().filter(|f| f.severity == severity).count()
}

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rayon::prelude::*;
use serde::Serialize;
use walkdir::WalkDir;

use crate::finding::{Finding, Severity};
use crate::manifest::Manifest;
use crate::rules::{scan_file_with, FileScan, Stats, TESTS_ONLY};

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
    /// A constant that calls a function needs `const_eval = True` in the crate's rule.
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

/// Scans a crate with its default features on.
pub fn scan_crate(manifest: &Manifest) -> Result<Scan> {
    scan_crate_with(manifest, &[], true)
}

/// Scans a crate with the given features on, besides the defaults if asked.
pub fn scan_crate_with(manifest: &Manifest, requested: &[String], default: bool) -> Result<Scan> {
    let features: BTreeSet<String> = manifest
        .enabled_features(requested, default)
        .into_iter()
        .collect();
    let features = &features;
    let dir = &manifest.dir;
    let files = source_files(dir);

    // Each file is read, parsed and walked on its own thread. A syntax tree
    // can't cross threads, so only the plain results come back.
    let scans: Vec<(String, FileScan)> = files
        .par_iter()
        .map(|path| {
            let source = fs::read_to_string(path)
                .with_context(|| format!("can't read {}", path.display()))?;
            let name = relative(dir, path);
            let scan = scan_file_with(&name, &source, features);
            Ok((name, scan))
        })
        .collect::<Result<_>>()?;

    // A file declared as `#[cfg(..)] mod name;` is under that `cfg`, and so is
    // every file below it. The declaration is in another file, so this is
    // worked out once all files are read.
    let mut conditional: Vec<String> = Vec::new();
    let mut erased: Vec<String> = Vec::new();
    let mut for_tests: Vec<String> = Vec::new();
    for (name, scan) in &scans {
        let folder = module_folder(name);
        for module in &scan.test_modules {
            for_tests.push(format!("{folder}{module}.rs"));
            for_tests.push(format!("{folder}{module}/"));
        }
        for (module, is_erased) in &scan.cfg_modules {
            // The same file can be declared twice, under a condition and its opposite.
            let counts = |of: &(String, bool)| of.0 == *module && !of.1;
            if scan.open_modules.contains(module)
                || (*is_erased && scan.cfg_modules.iter().any(counts))
            {
                continue;
            }
            let list = if *is_erased {
                &mut erased
            } else {
                &mut conditional
            };
            list.push(format!("{folder}{module}.rs"));
            list.push(format!("{folder}{module}/"));
        }
    }
    let under = |list: &[String], file: &str| {
        list.iter().any(|prefix| {
            file == prefix || (prefix.ends_with('/') && file.starts_with(prefix.as_str()))
        })
    };

    let declared: BTreeSet<&str> = scans
        .iter()
        .flat_map(|(_, scan)| scan.declared_macros.iter().map(String::as_str))
        .collect();

    let mut findings = manifest.findings.clone();
    let mut stats = Stats::default();
    let mut needs_const_eval = false;
    for (name, scan) in &scans {
        stats.add(&scan.stats);
        // A file whose module is under a false `cfg` is never checked by Rattle.
        if under(&erased, name) {
            continue;
        }
        needs_const_eval |= scan.needs_const_eval;
        let in_tests = under(&for_tests, name);
        findings.extend(scan.findings.iter().cloned().map(|mut finding| {
            if in_tests && finding.severity == Severity::Blocker {
                finding.severity = Severity::Review;
                finding.message.push_str(TESTS_ONLY);
            }
            finding
        }));
        let in_cfg_module = under(&conditional, name);
        findings.extend(
            scan.pending
                .iter()
                .filter(|(name, _)| !declared.contains(name.as_str()))
                .map(|(_, finding)| {
                    let mut finding = finding.clone();
                    if in_cfg_module && finding.severity == Severity::Blocker {
                        finding.severity = Severity::Review;
                        finding
                            .message
                            .push_str(" This file's module is under a `cfg`, so this matters only when that holds.");
                    }
                    finding
                }),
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

impl Scan {
    /// Forgets findings in source files that the build for Rattle's target doesn't read.
    pub fn only_in(&mut self, dir: &Path, compiled: &[PathBuf]) {
        let read: BTreeSet<String> = compiled.iter().map(|path| relative(dir, path)).collect();
        if read.is_empty() {
            return;
        }
        self.findings
            .retain(|f| !f.file.starts_with("src/") || read.contains(&f.file));
        self.blockers = count(&self.findings, Severity::Blocker);
        self.reviews = count(&self.findings, Severity::Review);
        self.ready = self.blockers == 0;
    }
}

/// The folder that holds the files of a file's child modules, with a trailing slash.
fn module_folder(file: &str) -> String {
    let (folder, name) = file.rsplit_once('/').unwrap_or(("", file));
    let stem = name.strip_suffix(".rs").unwrap_or(name);
    if matches!(stem, "mod" | "lib" | "main") {
        format!("{folder}/")
    } else {
        format!("{folder}/{stem}/")
    }
}

fn count(findings: &[Finding], severity: Severity) -> usize {
    findings.iter().filter(|f| f.severity == severity).count()
}

//! Fixes and lays out a crate with everything that it depends on.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde_json::Value;

use toml_edit::DocumentMut;

use crate::cargo::{Cargo, Undo};
use crate::finding::{Finding, Severity};
use crate::fix::{self, Tests};
use crate::manifest::Manifest;
use crate::port::{self, Root};
use crate::scan::Scan;
use crate::steps;

pub struct Options {
    pub path: PathBuf,
    pub out: PathBuf,
    pub rattle: String,
    pub features: Vec<String>,
    pub default_features: bool,
    pub test: bool,
    pub bold: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dependency {
    /// The name that the source uses.
    pub name: String,
    pub package: String,
    pub proc_macro: bool,
}

/// One crate of the tree.
pub struct Member {
    pub folder: String,
    pub version: String,
    pub before: usize,
    /// What still blocks it, apart from dependencies that are in the tree.
    pub left: Vec<Finding>,
    pub error: Option<String>,
}

pub struct Report {
    pub out: PathBuf,
    pub members: Vec<Member>,
    /// Names that a Bazel build can't tell apart, and the like.
    pub notes: Vec<String>,
    /// Whether Cargo builds the crate with every dependency replaced by its copy.
    pub together: std::result::Result<(), String>,
    pub tests: Tests,
}

impl Report {
    pub fn is_ready(&self) -> bool {
        self.together.is_ok()
            && self.tests.is_good()
            && self
                .members
                .iter()
                .all(|m| m.left.is_empty() && m.error.is_none())
    }

    pub fn human(&self) -> String {
        let mut out = String::new();
        let clear = self
            .members
            .iter()
            .filter(|m| m.left.is_empty() && m.error.is_none())
            .count();
        let _ = writeln!(
            out,
            "{} crate(s) in {}, {clear} with no known blocker",
            self.members.len(),
            self.out.display()
        );
        for member in &self.members {
            let _ = match &member.error {
                Some(error) => writeln!(
                    out,
                    "  FAILED  {} {}: {}",
                    member.folder,
                    member.version,
                    error.lines().next().unwrap_or("")
                ),
                None => writeln!(
                    out,
                    "  {} {} {}: {} blocker(s) before, {} after",
                    if member.left.is_empty() {
                        "clear  "
                    } else {
                        "BLOCKED"
                    },
                    member.folder,
                    member.version,
                    member.before,
                    member.left.len()
                ),
            };
            for finding in &member.left {
                let _ = writeln!(
                    out,
                    "            {} {}:{}  {}",
                    finding.rule, finding.file, finding.line, finding.message
                );
            }
        }
        for note in &self.notes {
            let _ = writeln!(out, "  note    {note}");
        }
        let _ = match &self.together {
            Ok(()) => writeln!(out, "Cargo builds the crate on these copies."),
            Err(error) => writeln!(
                out,
                "Cargo does NOT build the crate on these copies:\n{error}"
            ),
        };
        let _ = match &self.tests {
            Tests::NotRun => writeln!(out, "Tests: not run."),
            Tests::FailedBefore => writeln!(out, "Tests: they don't pass in the original here."),
            Tests::Same(count) => writeln!(out, "Tests: {count} passed, before and after."),
            Tests::Fewer { before, after } => {
                writeln!(out, "Tests: all {after} that are left pass, of {before}.")
            }
            Tests::Changed { before, after, .. } => {
                writeln!(out, "Tests: {before} passed before, and {after} now.")
            }
        };
        out
    }
}

/// A package's normal dependencies, from `cargo metadata` run on it.
pub fn direct_dependencies(metadata: &Value) -> Vec<Dependency> {
    let root = metadata["resolve"]["root"].as_str().unwrap_or_default();
    dependencies_of(metadata, root)
}

fn dependencies_of(metadata: &Value, id: &str) -> Vec<Dependency> {
    let node = metadata["resolve"]["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|node| node["id"] == id);
    let Some(node) = node else {
        return Vec::new();
    };
    node["deps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|dep| {
            dep["dep_kinds"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|kind| kind["kind"].is_null())
        })
        .filter_map(|dep| {
            let package = dep["pkg"].as_str()?.to_owned();
            let proc_macro = package_of(metadata, &package).is_some_and(|package| {
                package["targets"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|target| target["kind"][0] == "proc-macro")
            });
            Some(Dependency {
                name: dep["name"].as_str()?.to_owned(),
                package,
                proc_macro,
            })
        })
        .collect()
}

fn package_of<'a>(metadata: &'a Value, id: &str) -> Option<&'a Value> {
    metadata["packages"]
        .as_array()?
        .iter()
        .find(|package| package["id"] == id)
}

pub fn tree(options: &Options) -> Result<Report> {
    fs::create_dir_all(&options.out)?;
    let out = fs::canonicalize(&options.out)?;
    let target = out.join("target");
    let root_name = Manifest::load(&options.path)?.name;

    let mut fixed = fix::fix(&fix::Options {
        path: options.path.clone(),
        out: out.join(&root_name),
        features: options.features.clone(),
        default_features: options.default_features,
        test: options.test,
        bold: options.bold,
        careful: false,
        target: Some(target.clone()),
    })?;
    let root = Cargo {
        dir: out.join(&root_name),
        features: options.features.clone(),
        default_features: options.default_features,
        target: Some(target.clone()),
    };
    // After the fix, so that what only a macro needed is gone.
    let metadata = root.metadata()?;
    let root_id = metadata["resolve"]["root"]
        .as_str()
        .unwrap_or_default()
        .to_owned();

    let mut folders: BTreeMap<String, String> =
        BTreeMap::from([(root_id.clone(), root_name.clone())]);
    let mut queue = VecDeque::from([root_id.clone()]);
    let mut members = Vec::new();
    let mut ports = Vec::new();
    let mut notes = Vec::new();
    let mut patches = Vec::new();
    let mut indexing = steps::Indexing::new();
    let mut touched: BTreeMap<String, fix::Options> = BTreeMap::new();
    while let Some(id) = queue.pop_front() {
        let folder = folders[&id].clone();
        let package = package_of(&metadata, &id).context("cargo metadata lost a package")?;
        let version = package["version"].as_str().unwrap_or_default().to_owned();
        let features: Vec<String> = metadata["resolve"]["nodes"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|node| node["id"] == id.as_str())
            .and_then(|node| node["features"].as_array())
            .into_iter()
            .flatten()
            .filter_map(|f| f.as_str().map(str::to_owned))
            .collect();

        let is_root = id == root_id;
        let outcome = if is_root {
            Ok((fixed.before.clone(), fixed.after.clone()))
        } else {
            let manifest_path =
                PathBuf::from(package["manifest_path"].as_str().unwrap_or_default());
            let source = manifest_path.parent().unwrap_or(&manifest_path).to_owned();
            patches.push((
                package["name"].as_str().unwrap_or_default().to_owned(),
                folder.clone(),
            ));
            let how = fix::Options {
                path: source,
                out: out.join(&folder),
                features: features.clone(),
                default_features: false,
                test: false,
                bold: options.bold,
                careful: false,
                target: Some(target.clone()),
            };
            fix::fix(&how).map(|report| {
                indexing.extend(report.indexing.clone());
                if report.changes_api() {
                    touched.insert(folder.clone(), how);
                }
                (report.before, report.after)
            })
        };
        let (before, after) = match outcome {
            Ok(scans) => scans,
            Err(error) => {
                members.push(Member {
                    folder,
                    version,
                    before: 0,
                    left: Vec::new(),
                    error: Some(format!("{error:#}")),
                });
                continue;
            }
        };

        // What the fixed copy still depends on, at the versions that the root resolved.
        let still: Vec<String> = Manifest::load(&out.join(&folder))?
            .dependencies
            .iter()
            .chain(&Manifest::load(&out.join(&folder))?.optional)
            .map(|name| name.replace('-', "_"))
            .collect();
        let mut labels = Vec::new();
        for dependency in dependencies_of(&metadata, &id) {
            if dependency.proc_macro || !still.contains(&dependency.name) {
                continue;
            }
            let of = package_of(&metadata, &dependency.package)
                .context("cargo metadata lost a package")?;
            let name = of["name"].as_str().unwrap_or_default();
            if !folders.contains_key(&dependency.package) {
                let mut new = name.to_owned();
                if folders.values().any(|folder| *folder == new) {
                    new = format!("{name}-{}", of["version"].as_str().unwrap_or_default());
                    notes.push(format!("two versions of `{name}` are in the tree, and Rattle may not tell them apart"));
                }
                folders.insert(dependency.package.clone(), new);
                queue.push_back(dependency.package.clone());
            }
            let crate_name = of["targets"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|t| {
                    t["kind"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .any(|k| k == "lib" || k == "rlib")
                })
                .and_then(|t| t["name"].as_str())
                .unwrap_or(name)
                .replace('-', "_");
            if crate_name != dependency.name {
                notes.push(format!(
                    "`{folder}` calls `{name}` by the name `{}`, and a Rattle rule can't rename a crate",
                    dependency.name
                ));
            }
            labels.push(format!(
                "//{}:{}",
                folders[&dependency.package],
                port::rule_name(&crate_name)
            ));
        }
        let left = blockers(&after);
        members.push(Member {
            folder: folder.clone(),
            version,
            before: before
                .findings
                .iter()
                .filter(|f| f.severity == Severity::Blocker && f.rule != "M003")
                .count(),
            left,
            error: None,
        });
        ports.push((folder, after, features, labels, is_root));
    }

    port::write_module(&out, &options.rattle)?;
    fs::write(out.join(".bazelignore"), "target\n")?;
    for (folder, scan, features, labels, is_root) in &ports {
        write_build(&out.join(folder), scan, features, labels, *is_root, options)
            .with_context(|| format!("can't lay out {folder}"))?;
    }

    // One Cargo workspace over the copies, so that they are tried together.
    let mut workspace =
        format!("[workspace]\nmembers = [{root_name:?}]\nresolver = \"2\"\nexclude = [");
    workspace.push_str(
        &patches
            .iter()
            .map(|(_, folder)| format!("{folder:?}"))
            .collect::<Vec<_>>()
            .join(", "),
    );
    workspace.push_str("]\n\n[patch.crates-io]\n");
    for (index, (name, folder)) in patches.iter().enumerate() {
        let _ = writeln!(
            workspace,
            "r2r_{index} = {{ package = {name:?}, path = {folder:?} }}"
        );
    }
    // The root's own `[workspace]` would hide this one, and its patches with it.
    root.edit_manifest(|document| {
        if let Some(own) = document.remove("workspace") {
            let shared = ["package", "dependencies", "lints"];
            let mut kept = toml_edit::Table::new();
            kept.set_implicit(true);
            for key in shared {
                if let Some(item) = own.get(key) {
                    kept.insert(key, item.clone());
                }
            }
            if !kept.is_empty() {
                let mut around = DocumentMut::new();
                around.insert("workspace", toml_edit::Item::Table(kept));
                workspace.push('\n');
                workspace.push_str(&around.to_string().replace("[workspace]\n", ""));
            }
        }
    })?;
    fs::write(out.join("Cargo.toml"), workspace)?;
    let lock = out.join(&root_name).join("Cargo.lock");
    if lock.is_file() {
        fs::rename(&lock, out.join("Cargo.lock"))?;
    }
    // Each copy was tried by itself. What one of them lost can be what another needs.
    for _ in 0..8 {
        if !indexing.is_empty() {
            let mut undo = Undo::default();
            let count = steps::follow_indexing(&root, &indexing, true, &mut undo)?;
            if count > 0 {
                notes.push(format!(
                    "wrote out {count} index(es) by a type of a crate below"
                ));
            }
        }
        let Some(places) = root.errors()? else {
            break;
        };
        let failing: BTreeSet<String> = places
            .iter()
            .filter_map(|(path, _, _)| {
                let first = path.strip_prefix(&out).ok()?.components().next()?;
                Some(first.as_os_str().to_str()?.to_owned())
            })
            .collect();
        let mut again: BTreeMap<String, String> = BTreeMap::new();
        for (folder, _, _, labels, _) in &ports {
            if !failing.contains(folder) {
                continue;
            }
            let below = labels
                .iter()
                .filter_map(|l| Some(l.strip_prefix("//")?.split_once(':')?.0));
            for name in below.chain([folder.as_str()]) {
                if touched.contains_key(name) {
                    again.insert(name.to_owned(), folder.clone());
                }
            }
        }
        if again.is_empty() {
            break;
        }
        for (name, needs) in again {
            let Some(mut how) = touched.remove(&name) else {
                continue;
            };
            how.careful = true;
            how.bold = false;
            fs::remove_dir_all(&how.out)?;
            let report = fix::fix(&how)?;
            let Some((folder, scan, features, labels, is_root)) =
                ports.iter_mut().find(|port| port.0 == name)
            else {
                continue;
            };
            *scan = report.after;
            write_build(&how.out, scan, features, labels, *is_root, options)
                .with_context(|| format!("can't lay out {folder}"))?;
            if let Some(member) = members.iter_mut().find(|m| m.folder == name) {
                member.left = blockers(scan);
            }
            notes.push(format!(
                "`{name}` keeps everything that its users see, since `{needs}` needs it"
            ));
        }
    }
    let together = root.check().and_then(|()| uses_copies(&root, &patches));
    let mut tests = std::mem::replace(&mut fixed.tests, Tests::NotRun);
    if together.is_ok() {
        if let Tests::Same(before) | Tests::Fewer { after: before, .. } = tests {
            let after = root.test();
            if !(after.ok && after.passed == before) {
                tests = Tests::Changed {
                    before,
                    after: after.passed,
                    failed: after.failed,
                };
            }
        }
    }
    Ok(Report {
        out,
        members,
        notes,
        together,
        tests,
    })
}

fn blockers(scan: &Scan) -> Vec<Finding> {
    scan.findings
        .iter()
        .filter(|f| f.severity == Severity::Blocker && f.rule != "M003")
        .cloned()
        .collect()
}

/// A build says nothing about the copies unless Cargo took them, so make sure it did.
fn uses_copies(root: &Cargo, patches: &[(String, String)]) -> std::result::Result<(), String> {
    let metadata = root.metadata().map_err(|error| format!("{error:#}"))?;
    let nodes: BTreeSet<&str> = metadata["resolve"]["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|node| node["id"].as_str())
        .collect();
    let original: Vec<String> = metadata["packages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|package| !package["source"].is_null())
        .filter(|package| package["id"].as_str().is_some_and(|id| nodes.contains(id)))
        .filter(|package| {
            patches
                .iter()
                .any(|(name, _)| package["name"] == name.as_str())
        })
        .map(|package| {
            format!(
                "{} {}",
                package["name"].as_str().unwrap_or_default(),
                package["version"].as_str().unwrap_or_default()
            )
        })
        .collect();
    if original.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "Cargo built the original and not the copy of: {}",
            original.join(", ")
        ))
    }
}

fn write_build(
    folder: &std::path::Path,
    scan: &Scan,
    features: &[String],
    labels: &[String],
    is_root: bool,
    options: &Options,
) -> Result<()> {
    let manifest = Manifest::load(folder)?;
    let root = if manifest.lib_root.is_some() {
        Root::Lib
    } else {
        Root::Bin
    };
    port::port(
        &manifest,
        scan,
        &port::Options {
            out: folder.to_owned(),
            rattle: options.rattle.clone(),
            root: Some(root),
            edition: None,
            features: if is_root {
                options.features.clone()
            } else {
                features.to_vec()
            },
            default_features: is_root && options.default_features,
            force: true,
            deps: labels.to_vec(),
            module: false,
        },
    )?;
    Ok(())
}

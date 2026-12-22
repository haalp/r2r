use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use toml::Value;

use crate::finding::{Finding, Severity};
use crate::rules::eval_cfg;

/// What a port needs to know from `Cargo.toml`.
#[derive(Debug, Clone)]
pub struct Manifest {
    pub dir: PathBuf,
    pub name: String,
    /// `None` when the edition is inherited from a workspace we did not read.
    pub edition: Option<String>,
    pub features: BTreeMap<String, Vec<String>>,
    pub dependencies: Vec<String>,
    /// Optional dependencies, each of which may be a feature of its own name.
    pub optional: Vec<String>,
    pub version: String,
    /// The library's own name, if it isn't the package's.
    pub lib_name: Option<String>,
    pub dev_dependencies: Vec<String>,
    pub build_script: bool,
    pub proc_macro: bool,
    /// Library root relative to the crate's folder, if the crate has one.
    pub lib_root: Option<String>,
    /// Binary root relative to the crate's folder, if the crate has one.
    pub bin_root: Option<String>,
    pub findings: Vec<Finding>,
}

const MANIFEST: &str = "Cargo.toml";

impl Manifest {
    pub fn load(dir: &Path) -> Result<Manifest> {
        let path = dir.join(MANIFEST);
        let text =
            fs::read_to_string(&path).with_context(|| format!("can't read {}", path.display()))?;
        let doc: Value = text
            .parse()
            .with_context(|| format!("{} is not valid TOML", path.display()))?;

        let Some(package) = doc.get("package").and_then(Value::as_table) else {
            bail!(
                "{} has no [package]. Point r2r at one crate, not at a workspace root.",
                path.display()
            );
        };
        let name = package
            .get("name")
            .and_then(Value::as_str)
            .context("[package] has no name")?
            .to_owned();

        let mut findings = Vec::new();

        // Cargo's own default is 2015 when the key is absent.
        let edition = match package.get("edition") {
            None => Some("2015".to_owned()),
            Some(Value::String(e)) => Some(e.clone()),
            Some(_) => {
                findings.push(Finding::new(
                    "M005",
                    Severity::Review,
                    MANIFEST,
                    0,
                    "the edition is inherited from a workspace. Pass --edition, or Rattle reads the files as 2024 and some temporaries are dropped earlier.",
                ));
                None
            }
        };

        let build_script = match package.get("build") {
            Some(Value::Boolean(false)) => false,
            Some(Value::String(_)) => true,
            _ => dir.join("build.rs").is_file(),
        };
        if build_script {
            findings.push(Finding::new(
                "M001",
                Severity::Blocker,
                MANIFEST,
                0,
                "the crate has a build script. Rattle has none, so whatever it generates has to be checked in as source.",
            ));
        }

        let lib_table = doc.get("lib").and_then(Value::as_table);
        let proc_macro = lib_table
            .and_then(|t| t.get("proc-macro").or_else(|| t.get("proc_macro")))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if proc_macro {
            findings.push(Finding::new(
                "M002",
                Severity::Blocker,
                MANIFEST,
                0,
                "this is a procedural-macro crate. Rattle has no procedural macros.",
            ));
        }

        let lib_root = lib_table
            .and_then(|t| t.get("path"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| {
                dir.join("src/lib.rs")
                    .is_file()
                    .then(|| "src/lib.rs".to_owned())
            });

        let bins = doc.get("bin").and_then(Value::as_array);
        let bin_root = bins
            .and_then(|b| b.first())
            .and_then(|b| b.get("path"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| {
                dir.join("src/main.rs")
                    .is_file()
                    .then(|| "src/main.rs".to_owned())
            });
        let extra_bins = bins.map_or(0, |b| b.len().saturating_sub(1))
            + usize::from(dir.join("src/bin").is_dir());
        if extra_bins > 0 {
            findings.push(Finding::new(
                "M006",
                Severity::Review,
                MANIFEST,
                0,
                "the crate has more than one binary. A Rattle package holds one root, so only the first is ported.",
            ));
        }
        for root in [&lib_root, &bin_root].into_iter().flatten() {
            if !root.starts_with("src/") {
                findings.push(Finding::new(
                    "M010",
                    Severity::Blocker,
                    MANIFEST,
                    0,
                    format!("the crate's root is `{root}`, outside `src/`. Rattle reads a crate's code from `src/` only, so move it there. Nothing outside `src/` was scanned."),
                ));
            }
        }
        if lib_root.is_some() && bin_root.is_some() {
            findings.push(Finding::new(
                "M007",
                Severity::Review,
                MANIFEST,
                0,
                "the crate has both a library and a binary. Rattle wants a folder for each, so choose one with --root lib or --root bin.",
            ));
        }

        let mut features = BTreeMap::new();
        if let Some(table) = doc.get("features").and_then(Value::as_table) {
            for (key, value) in table {
                let enables = value
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                features.insert(key.clone(), enables);
            }
        }

        // name -> optional, over [dependencies] and every [target.*.dependencies].
        let mut declared: BTreeMap<String, bool> = BTreeMap::new();
        let mut tables = vec![doc.get("dependencies")];
        if let Some(targets) = doc.get("target").and_then(Value::as_table) {
            tables.extend(
                targets
                    .iter()
                    .filter(|(condition, _)| may_be_linux(condition))
                    .map(|(_, target)| target.get("dependencies")),
            );
        }
        for table in tables.into_iter().flatten().filter_map(Value::as_table) {
            for (name, spec) in table {
                let optional = spec
                    .get("optional")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let entry = declared.entry(name.clone()).or_insert(optional);
                *entry &= optional;
            }
        }
        let by_default = default_dependencies(&features);
        let mut dependencies = Vec::new();
        for (dep, optional) in &declared {
            if *optional && !by_default.contains(dep) {
                findings.push(Finding::new(
                    "M009",
                    Severity::Info,
                    MANIFEST,
                    0,
                    format!("`{dep}` is an optional dependency that the default features leave off. Turning it on would need it ported."),
                ));
                continue;
            }
            dependencies.push(dep.clone());
            findings.push(Finding::new(
                "M003",
                Severity::Blocker,
                MANIFEST,
                0,
                format!("depends on `{dep}`. Rattle has no package manager, so this crate has to be ported first and named in `deps`."),
            ));
        }

        let dev_dependencies = table_keys(doc.get("dev-dependencies"));
        for dep in &dev_dependencies {
            findings.push(Finding::new(
                "M004",
                Severity::Review,
                MANIFEST,
                0,
                format!("tests depend on `{dep}`. Rattle proves #[test] functions with the crate, so port it into `test_deps` or drop those tests."),
            ));
        }

        for folder in ["tests", "benches", "examples"] {
            if dir.join(folder).is_dir() {
                findings.push(Finding::new(
                    "M008",
                    Severity::Info,
                    MANIFEST,
                    0,
                    format!("`{folder}/` is not ported. Only the crate's own `src/` moves."),
                ));
            }
        }

        let optional = declared
            .iter()
            .filter(|(_, optional)| **optional)
            .map(|(name, _)| name.clone())
            .collect();
        let version = package
            .get("version")
            .and_then(Value::as_str)
            .unwrap_or("0.0.0")
            .to_owned();
        let lib_name = lib_table
            .and_then(|t| t.get("name"))
            .and_then(Value::as_str)
            .map(str::to_owned);

        Ok(Manifest {
            dir: dir.to_path_buf(),
            name,
            edition,
            features,
            dependencies,
            optional,
            version,
            lib_name,
            dev_dependencies,
            build_script,
            proc_macro,
            lib_root,
            bin_root,
            findings,
        })
    }

    /// The features that are on, after following each one to what it enables.
    ///
    /// An optional dependency that is on counts as a feature of its name.
    pub fn enabled_features(&self, requested: &[String], default: bool) -> Vec<String> {
        let mut on = BTreeSet::new();
        let mut queue: Vec<String> = requested.to_vec();
        if default {
            queue.push("default".to_owned());
        }
        while let Some(feature) = queue.pop() {
            if feature.starts_with("dep:") {
                continue;
            }
            // `x/y` turns x on too, and `x?/y` doesn't.
            let feature = match feature.split_once('/') {
                Some((of, _)) if of.ends_with('?') => continue,
                Some((of, _)) => of.to_owned(),
                None => feature,
            };
            let Some(enables) = self.features.get(&feature) else {
                if self.optional.contains(&feature) {
                    on.insert(feature);
                }
                continue;
            };
            if on.insert(feature) {
                queue.extend(enables.iter().cloned());
            }
        }
        on.remove("default");
        on.into_iter().collect()
    }
}

/// Whether a `[target.'..']` could hold for Rattle's one target.
fn may_be_linux(condition: &str) -> bool {
    let Some(inner) = condition
        .strip_prefix("cfg(")
        .and_then(|c| c.strip_suffix(')'))
    else {
        return condition.starts_with("x86_64-") && condition.contains("linux");
    };
    let none = BTreeSet::new();
    syn::parse_str::<syn::Meta>(inner).map_or(true, |meta| eval_cfg(&meta, &none) != Some(false))
}

/// The optional dependencies that the default features turn on: by `dep:x`,
/// by `x/feature`, or by the feature that an optional dependency implies.
fn default_dependencies(features: &BTreeMap<String, Vec<String>>) -> BTreeSet<String> {
    let mut on = BTreeSet::new();
    let mut seen = BTreeSet::new();
    let mut queue = vec!["default".to_owned()];
    while let Some(entry) = queue.pop() {
        if let Some(dep) = entry.strip_prefix("dep:") {
            on.insert(dep.to_owned());
        } else if let Some((dep, _)) = entry.split_once('/') {
            // `x?/feature` only passes a feature along, and turns nothing on.
            if !dep.ends_with('?') {
                on.insert(dep.to_owned());
            }
        } else if let Some(enables) = features.get(&entry) {
            if seen.insert(entry) {
                queue.extend(enables.iter().cloned());
            }
        } else if entry != "default" {
            on.insert(entry);
        }
    }
    on
}

fn table_keys(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_table)
        .map(|t| t.keys().cloned().collect())
        .unwrap_or_default()
}

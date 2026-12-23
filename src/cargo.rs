//! Runs Cargo on a copy of a crate, and edits its manifest.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{bail, Context, Result};
use serde_json::Value;
use toml_edit::DocumentMut;

pub struct Cargo {
    pub dir: PathBuf,
    pub features: Vec<String>,
    pub default_features: bool,
    /// A target folder to share between crates, so that dependencies build once.
    pub target: Option<PathBuf>,
}

/// What a build script told Cargo.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ScriptOutput {
    pub cfgs: Vec<String>,
    pub env: Vec<(String, String)>,
    pub links: Vec<String>,
    pub out_dir: PathBuf,
}

#[derive(Debug, Default)]
pub struct TestRun {
    pub ok: bool,
    pub passed: usize,
    pub failed: Vec<String>,
}

impl Cargo {
    pub fn command(&self, verb: &str) -> Command {
        let mut command = Command::new("cargo");
        command.arg(verb).current_dir(&self.dir);
        if let Some(target) = &self.target {
            command.env("CARGO_TARGET_DIR", target);
        }
        if !self.default_features {
            command.arg("--no-default-features");
        }
        if !self.features.is_empty() {
            command.arg("--features").arg(self.features.join(","));
        }
        command
    }

    /// What Cargo printed, if the crate doesn't compile.
    pub fn check(&self) -> std::result::Result<(), String> {
        match self.command("check").arg("--quiet").output() {
            Ok(output) if output.status.success() => Ok(()),
            Ok(output) => Err(String::from_utf8_lossy(&output.stderr).into_owned()),
            Err(error) => Err(format!("can't run cargo: {error}")),
        }
    }

    /// Paths are from the workspace's root, which can be the folder above.
    fn source_file(&self, name: &str) -> PathBuf {
        let file = self.dir.join(name);
        match self.dir.parent().filter(|_| !file.is_file()) {
            Some(above) => above.join(name),
            None => file,
        }
    }

    /// Each `slice[index]` whose index is of a type that can't be one: the file,
    /// the place of `index`, and its type.
    pub fn bad_indexes(
        &self,
        whole_tree: bool,
    ) -> Result<Vec<(PathBuf, std::ops::Range<usize>, String)>> {
        let messages = if whole_tree {
            let output = self
                .command("check")
                .args(["--keep-going", "--message-format=json"])
                .output()
                .context("can't run cargo")?;
            lines_of_json(&output)
        } else {
            self.messages()?
        };
        let mut found = Vec::new();
        for message in messages {
            let message = &message["message"];
            let text = message["message"].as_str().unwrap_or_default();
            let Some((_, by)) = text.split_once("cannot be indexed by `") else {
                continue;
            };
            let by = by.trim_end_matches('`');
            let by = by.rsplit("::").next().unwrap_or(by).to_owned();
            for span in message["spans"].as_array().into_iter().flatten() {
                let (Some(file), Some(start), Some(end), true, true) = (
                    span["file_name"].as_str(),
                    span["byte_start"].as_u64(),
                    span["byte_end"].as_u64(),
                    span["is_primary"] == true,
                    span["expansion"].is_null(),
                ) else {
                    continue;
                };
                let entry = (
                    self.source_file(file),
                    start as usize..end as usize,
                    by.clone(),
                );
                if !found.contains(&entry) {
                    found.push(entry);
                }
            }
        }
        Ok(found)
    }

    /// Where rustc's errors are, as file, line and column. One inside a macro
    /// is where the macro is called. `None` if the crate compiles.
    pub fn errors(&self) -> Result<Option<Vec<(PathBuf, usize, usize)>>> {
        self.errors_of(None)
    }

    /// The same for one package of the tree, which is much faster to check.
    pub fn errors_of(&self, package: Option<&str>) -> Result<Option<Vec<(PathBuf, usize, usize)>>> {
        let mut command = self.command("check");
        if let Some(package) = package {
            command.args(["--package", package]);
        }
        let output = command
            .args(["--keep-going", "--message-format=json"])
            .output()
            .context("can't run cargo")?;
        if output.status.success() {
            return Ok(None);
        }
        let mut found = Vec::new();
        for message in lines_of_json(&output) {
            let message = &message["message"];
            if message["level"] != "error" {
                continue;
            }
            for span in message["spans"].as_array().into_iter().flatten() {
                if span["is_primary"] != true {
                    continue;
                }
                let mut span = span;
                while span["expansion"]["span"].is_object() {
                    span = &span["expansion"]["span"];
                }
                let number = |key: &str| span[key].as_u64().unwrap_or(0) as usize;
                let file = self.source_file(span["file_name"].as_str().unwrap_or_default());
                let place = (file, number("line_start"), number("column_start"));
                if !found.contains(&place) {
                    found.push(place);
                }
            }
        }
        Ok(Some(found))
    }

    pub fn test(&self) -> TestRun {
        let Ok(output) = self.command("test").arg("--no-fail-fast").output() else {
            return TestRun::default();
        };
        let text = String::from_utf8_lossy(&output.stdout);
        TestRun {
            ok: output.status.success(),
            passed: count_passed(&text),
            failed: text
                .lines()
                .filter_map(|line| {
                    Some(
                        line.strip_prefix("test ")?
                            .strip_suffix(" ... FAILED")?
                            .to_owned(),
                    )
                })
                .collect(),
        }
    }

    /// Cargo's JSON messages about this package alone.
    fn messages(&self) -> Result<Vec<Value>> {
        self.messages_with(&[], "")
    }

    fn messages_with(&self, more: &[&str], flags: &str) -> Result<Vec<Value>> {
        let here = fs::canonicalize(&self.dir)?;
        let marker = format!("path+file://{}#", here.display());
        let mut command = self.command("check");
        if !flags.is_empty() {
            // A crate can turn a lint off, so ask for it over its head.
            command.env("RUSTFLAGS", flags);
        }
        let output = command
            .arg("--message-format=json")
            .args(more)
            .output()
            .context("can't run cargo")?;
        Ok(lines_of_json(&output)
            .into_iter()
            .filter(|message| {
                message["package_id"]
                    .as_str()
                    .is_some_and(|id| id.starts_with(&marker))
            })
            .collect())
    }

    pub fn script_output(&self) -> Result<Option<ScriptOutput>> {
        let strings = |value: &Value| -> Vec<String> {
            value
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        };
        Ok(self
            .messages()?
            .iter()
            .find(|message| message["reason"] == "build-script-executed")
            .map(|message| ScriptOutput {
                cfgs: strings(&message["cfgs"]),
                env: message["env"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|pair| {
                        Some((pair[0].as_str()?.to_owned(), pair[1].as_str()?.to_owned()))
                    })
                    .collect(),
                links: strings(&message["linked_libs"]),
                out_dir: message["out_dir"].as_str().unwrap_or_default().into(),
            }))
    }

    /// The files that rustc reads to build the crate for this target, from its
    /// dep-info. A module that a `cfg_if!` leaves out is not among them.
    pub fn compiled_files(&self) -> Result<Vec<PathBuf>> {
        Ok(self.files_of(self.messages()?))
    }

    /// The same for the crate and all it depends on.
    pub fn all_compiled_files(&self) -> Result<Vec<PathBuf>> {
        let output = self
            .command("check")
            .arg("--message-format=json")
            .output()
            .context("can't run cargo")?;
        Ok(self.files_of(lines_of_json(&output)))
    }

    fn files_of(&self, messages: Vec<Value>) -> Vec<PathBuf> {
        let mut files = Vec::new();
        for message in messages {
            if message["reason"] != "compiler-artifact"
                || message["target"]["kind"][0] == "custom-build"
            {
                continue;
            }
            for artifact in message["filenames"].as_array().into_iter().flatten() {
                let artifact = Path::new(artifact.as_str().unwrap_or_default());
                let Some(stem) = artifact.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                let info = artifact
                    .with_file_name(format!("{}.d", stem.strip_prefix("lib").unwrap_or(stem)));
                let Ok(text) = fs::read_to_string(info) else {
                    continue;
                };
                // Each file also has a line of its own, `path:`, with no target before it.
                for line in text.lines() {
                    if let Some(path) = line.strip_suffix(':') {
                        files.push(self.dir.join(path.replace("\\ ", " ")));
                    }
                }
            }
        }
        files
    }

    /// What rustc suggests for one of its lints: file, byte range and replacement.
    pub fn suggestions(
        &self,
        lint: &str,
    ) -> Result<Vec<(PathBuf, std::ops::Range<usize>, String)>> {
        let mut found = Vec::new();
        // Rattle parses the code for tests too, so a lint is followed there as well.
        let flag = format!("--force-warn {lint}");
        let mut messages = self.messages_with(&[], &flag)?;
        messages.extend(self.messages_with(&["--lib", "--tests"], &flag)?);
        for message in messages {
            let message = &message["message"];
            if message["code"]["code"] != lint {
                continue;
            }
            for child in message["children"].as_array().into_iter().flatten() {
                for span in child["spans"].as_array().into_iter().flatten() {
                    let (Some(file), Some(start), Some(end), Some(text)) = (
                        span["file_name"].as_str(),
                        span["byte_start"].as_u64(),
                        span["byte_end"].as_u64(),
                        span["suggested_replacement"].as_str(),
                    ) else {
                        continue;
                    };
                    let entry = (
                        self.dir.join(file),
                        start as usize..end as usize,
                        text.to_owned(),
                    );
                    if !found.contains(&entry) {
                        found.push(entry);
                    }
                }
            }
        }
        Ok(found)
    }

    /// `cargo metadata`, as a build for Rattle's one target sees it.
    pub fn metadata(&self) -> Result<Value> {
        let output = self
            .command("metadata")
            .args([
                "--format-version=1",
                "--filter-platform=x86_64-unknown-linux-gnu",
            ])
            .output()
            .context("can't run cargo")?;
        if !output.status.success() {
            bail!(
                "cargo metadata failed:\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(serde_json::from_slice(&output.stdout)?)
    }

    /// Edits `Cargo.toml` in place, and returns its old text.
    pub fn edit_manifest(&self, edit: impl FnOnce(&mut DocumentMut)) -> Result<String> {
        let path = self.dir.join("Cargo.toml");
        let old = fs::read_to_string(&path)?;
        let mut document: DocumentMut = old.parse()?;
        edit(&mut document);
        fs::write(&path, document.to_string())?;
        Ok(old)
    }

    pub fn restore_manifest(&self, text: &str) -> Result<()> {
        Ok(fs::write(self.dir.join("Cargo.toml"), text)?)
    }
}

fn lines_of_json(output: &Output) -> Vec<Value> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn count_passed(text: &str) -> usize {
    text.lines()
        .filter_map(|line| line.strip_prefix("test result: ")?.split_once(". "))
        .filter_map(|(_, rest)| rest.split(' ').next()?.parse::<usize>().ok())
        .sum()
}

/// Files that a step changes, so that the step can be undone as a whole.
#[derive(Default)]
pub struct Undo {
    files: Vec<(PathBuf, Option<Vec<u8>>)>,
}

impl Undo {
    pub fn write(&mut self, path: &Path, contents: impl AsRef<[u8]>) -> Result<()> {
        self.remember(path);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        Ok(fs::write(path, contents)?)
    }

    pub fn remove(&mut self, path: &Path) -> Result<()> {
        self.remember(path);
        Ok(fs::remove_file(path)?)
    }

    pub fn remember(&mut self, path: &Path) {
        self.files.push((path.to_owned(), fs::read(path).ok()));
    }

    pub fn undo(self) -> Result<()> {
        for (path, old) in self.files.into_iter().rev() {
            match old {
                Some(bytes) => fs::write(&path, bytes)?,
                None => {
                    let _ = fs::remove_file(&path);
                }
            }
        }
        Ok(())
    }
}

//! Fixes blockers in a copy of a crate.
//!
//! Only edits that keep the meaning of ordinary Rust are made, so there is no
//! `cfg` for Rattle in the result. Cargo is the referee: an edit that breaks
//! `cargo check` is dropped, and the tests are compared before and after.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use quote::ToTokens;
use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use toml_edit::{DocumentMut, TableLike};
use walkdir::WalkDir;

use crate::bold;
use crate::cargo::{Cargo, Undo};
use crate::expand::expand;
use crate::finding::Severity;
use crate::manifest::Manifest;
use crate::pin::{go_portable, pin, replace, Pinned};
use crate::rules::{block_uses, is_text_or_slice, self_associated_result, uses_of, FINAL_METHODS};
use crate::scan::{relative, scan_crate_with, source_files, Scan};
use crate::steps;
use crate::tree;

/// A file larger than this is not written out as an array.
const MAX_INCLUDED_BYTES: usize = 64 * 1024;

pub struct Options {
    pub path: PathBuf,
    pub out: PathBuf,
    pub features: Vec<String>,
    pub default_features: bool,
    pub test: bool,
    /// Also make edits that take something away: see `bold.rs`.
    pub bold: bool,
    /// Leave alone what the crate's users can see, even where that keeps a blocker.
    pub careful: bool,
    /// A target folder to share between crates.
    pub target: Option<PathBuf>,
}

/// One replacement in one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edit {
    pub rule: &'static str,
    /// The line of the finding that this fixes.
    pub line: usize,
    pub range: Range<usize>,
    pub text: String,
    /// What to try if `text` doesn't compile, as in a crate without `std`.
    pub otherwise: Option<String>,
    pub what: String,
}

/// How the crate's tests did before and after.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tests {
    NotRun,
    /// They didn't pass before any edit, so they can't judge one.
    FailedBefore,
    Same(usize),
    /// All that are left pass. The others went with code that was taken out, as SIMD is.
    Fewer {
        before: usize,
        after: usize,
    },
    Changed {
        before: usize,
        after: usize,
        failed: Vec<String>,
    },
}

impl Tests {
    pub fn is_good(&self) -> bool {
        !matches!(self, Tests::Changed { .. })
    }
}

pub struct Report {
    pub out: PathBuf,
    pub before: Scan,
    pub after: Scan,
    pub kept: Vec<(String, Edit)>,
    pub dropped: Vec<(String, Edit)>,
    pub moved_root: Option<String>,
    pub script: Pinned,
    /// What was done to the crate as a whole.
    pub steps: Vec<String>,
    /// How many conditions now choose portable code instead of x86's own.
    pub portable: usize,
    /// Dependencies that were only there for their macros.
    pub removed_macros: Vec<String>,
    pub tests: Tests,
    /// How the crate's users have to index a slice by its types now.
    pub(crate) indexing: steps::Indexing,
}

impl Report {
    /// Whether something changed that a user of the crate may need as it was.
    pub fn changes_api(&self) -> bool {
        !self.removed_macros.is_empty()
            || self
                .steps
                .iter()
                .any(|step| step.starts_with("S021") || step.contains("REMOVED"))
            || self
                .kept
                .iter()
                .any(|(_, edit)| edit.what.contains("REMOVED"))
    }

    pub fn human(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "{}: {} blocker(s) before, {} after. The copy is in {}",
            self.after.name,
            self.before.blockers,
            self.after.blockers,
            self.out.display()
        );
        if let Some(root) = &self.moved_root {
            let _ = writeln!(out, "  fixed   M010 {root}  moved into src/");
        }
        match &self.script {
            Pinned::NoScript => {}
            Pinned::Done { cfgs, env, files } => {
                let _ = writeln!(out, "  fixed   M001 build script replaced by what it said here: {cfgs} cfg(s), {env} env value(s), {files} generated file(s)");
            }
            Pinned::Kept(why) => {
                let _ = writeln!(out, "  kept    M001 build script: {why}");
            }
        }
        for step in &self.steps {
            let _ = writeln!(out, "  fixed   {step}");
        }
        if self.portable > 0 {
            let _ = writeln!(
                out,
                "  fixed   S005 {} condition(s) now choose the crate's portable code",
                self.portable
            );
        }
        if !self.removed_macros.is_empty() {
            let _ = writeln!(
                out,
                "  fixed   M003 no longer needs the macros of {}",
                self.removed_macros.join(", ")
            );
        }
        for (title, edits) in [("fixed  ", &self.kept), ("dropped", &self.dropped)] {
            for (file, edit) in edits {
                let _ = writeln!(
                    out,
                    "  {title} {} {file}:{}  {}",
                    edit.rule, edit.line, edit.what
                );
            }
        }
        if !self.dropped.is_empty() {
            let _ = writeln!(out, "Dropped edits broke `cargo check`.");
        }
        for finding in &self.after.findings {
            if finding.severity == Severity::Blocker {
                let _ = writeln!(
                    out,
                    "  left    {} {}:{}  {}",
                    finding.rule, finding.file, finding.line, finding.message
                );
            }
        }
        let _ = match &self.tests {
            Tests::NotRun => writeln!(out, "Tests: not run."),
            Tests::FailedBefore => writeln!(
                out,
                "Tests: they don't pass in the original here, so they say nothing about the fixes."
            ),
            Tests::Same(count) => writeln!(out, "Tests: {count} passed, before and after."),
            Tests::Fewer { before, after } => writeln!(
                out,
                "Tests: all {after} that are left pass. {} went with the code that was taken out.",
                before - after
            ),
            Tests::Changed {
                before,
                after,
                failed,
            } => {
                let _ = writeln!(
                    out,
                    "Tests: {before} passed before, and {after} now. Look at these before you use the copy:"
                );
                for name in failed {
                    let _ = writeln!(out, "  {name}");
                }
                if failed.is_empty() {
                    let _ = writeln!(
                        out,
                        "  (none failed by name, so some tests no longer compile; they may use what was removed)"
                    );
                }
                Ok(())
            }
        };
        out
    }
}

/// How many times to look again, since what an edit writes may need one itself.
const ROUNDS: usize = 3;

pub fn fix(options: &Options) -> Result<Report> {
    let original = Manifest::load(&options.path)?;
    let scan = |manifest: &Manifest| {
        scan_crate_with(manifest, &options.features, options.default_features)
    };
    let mut before = scan(&original)?;

    let out = &options.out;
    if out.exists() && fs::read_dir(out)?.next().is_some() {
        bail!("{} is not empty. Choose a new folder.", out.display());
    }
    copy_crate(&options.path, out)?;
    let cargo = Cargo {
        dir: out.clone(),
        features: options.features.clone(),
        default_features: options.default_features,
        target: options.target.clone(),
    };
    if let Err(error) = cargo.check() {
        bail!("the crate doesn't pass `cargo check` before any edit, so no fix can be judged:\n{error}");
    }
    before.only_in(out, &cargo.compiled_files()?);
    // Each later scan is of the copy as it is then, and only of what the build reads.
    let scan = |manifest: &Manifest| -> Result<Scan> {
        let mut found = scan(manifest)?;
        found.only_in(out, &cargo.compiled_files()?);
        Ok(found)
    };
    let tests_before = options.test.then(|| cargo.test());

    let moved_root = move_root(out, &original, &cargo)?;
    let script = pin(&cargo, original.build_script)?;

    let mut kept: Vec<(String, Edit)> = Vec::new();
    let mut dropped: Vec<(String, Edit)> = Vec::new();
    let steps = steps::all(&cargo)?;
    for _ in 0..ROUNDS {
        let manifest = Manifest::load(out)?;
        let scan = scan(&manifest)?;
        let planned = plan(&cargo, &manifest, &scan, options, &dropped)?;
        if planned.is_empty() {
            break;
        }
        let expanded = planned.iter().any(|(_, _, edit)| edit.rule == "S007");
        let (new, bad) = try_edits(&cargo, planned)?;
        let progress = !new.is_empty();
        kept.extend(new);
        dropped.extend(bad);
        if expanded {
            // A derive's import has no use once the derive is written out.
            steps::follow_lint(&cargo, "unused_imports")?;
        }
        if !progress {
            break;
        }
    }

    let mut steps = steps;
    let mut indexing = steps::Indexing::new();
    if options.bold && !options.careful {
        steps.extend(steps::drop_unwind_markers(&cargo)?);
        if let Some((said, how)) = steps::write_out_indexing(&cargo)? {
            steps.push(said);
            indexing = how;
        }
    }
    steps.extend(steps::constants(
        &cargo,
        &scan,
        options.bold,
        options.careful,
    )?);
    let portable = choose_portable(&cargo, &scan)?;
    if options.bold {
        let manifest = Manifest::load(out)?;
        let planned = bold::edits(&cargo, &scan(&manifest)?)?;
        if !planned.is_empty() {
            let (new, bad) = try_edits(&cargo, planned)?;
            kept.extend(new);
            dropped.extend(bad);
        }
    }

    let tests = match tests_before {
        None => Tests::NotRun,
        Some(before) if !before.ok => Tests::FailedBefore,
        Some(before) => {
            let after = cargo.test();
            if after.ok && after.passed == before.passed {
                Tests::Same(before.passed)
            } else if after.ok && after.passed > 0 && after.passed < before.passed {
                Tests::Fewer {
                    before: before.passed,
                    after: after.passed,
                }
            } else {
                Tests::Changed {
                    before: before.passed,
                    after: after.passed,
                    failed: after.failed,
                }
            }
        }
    };
    // Last, since a crate that passes a derive on to its users has tests of it.
    let removed_macros = if options.careful {
        Vec::new()
    } else {
        drop_macro_dependencies(&cargo)?
    };

    let after = scan(&Manifest::load(out)?)?;
    Ok(Report {
        out: out.clone(),
        before,
        after,
        kept,
        dropped,
        moved_root,
        script,
        steps,
        portable,
        removed_macros,
        tests,
        indexing,
    })
}

/// Tries the crate's portable code, if x86's own instructions block it.
fn choose_portable(cargo: &Cargo, scan: &steps::Scanner) -> Result<usize> {
    let blocked = || -> Result<usize> {
        let scan = scan(&Manifest::load(&cargo.dir)?)?;
        Ok(scan
            .findings
            .iter()
            .filter(|f| f.severity == Severity::Blocker && ["S004", "S005"].contains(&f.rule))
            .count())
    };
    let before = blocked()?;
    if before == 0 {
        return Ok(0);
    }
    let mut undo = Undo::default();
    let changed = go_portable(cargo, &mut undo)?;
    if changed > 0 && cargo.check().is_ok() && blocked()? < before {
        return Ok(changed);
    }
    undo.undo()?;
    Ok(0)
}

pub(crate) type Planned = (PathBuf, String, Edit);

fn plan(
    cargo: &Cargo,
    manifest: &Manifest,
    scan: &Scan,
    options: &Options,
    dropped: &[(String, Edit)],
) -> Result<Vec<Planned>> {
    let out = &cargo.dir;
    // The scan knows which code Rattle erases, so it has the last word.
    let wanted = |rule: &str, file: &str, line: usize| {
        // How a `HashMap` is made is only a review, but the edit means the same.
        rule == "S035"
            || scan.findings.iter().any(|finding| {
                finding.severity == Severity::Blocker
                    && finding.rule == rule
                    && finding.file == file
                    && finding.line == line
            })
    };
    let files = source_files(out);
    let mut planned = Vec::new();
    for path in &files {
        let source = fs::read_to_string(path)?;
        let name = relative(out, path);
        for edit in edits(&source, path.parent().unwrap_or(out)) {
            if wanted(edit.rule, &name, edit.line) {
                planned.push((path.clone(), name.clone(), edit));
            }
        }
    }
    let features: BTreeSet<String> = manifest
        .enabled_features(&options.features, options.default_features)
        .into_iter()
        .collect();
    let expanded = expand(cargo, &files, &features, |path, line| {
        wanted("S007", &relative(out, path), line)
    })?;
    planned.extend(
        expanded
            .into_iter()
            .map(|(path, edit)| (path.clone(), relative(out, &path), edit)),
    );
    // Of edits that overlap, the later ones wait for the next round.
    planned.sort_by(|(a, _, x), (b, _, y)| (a, x.range.start).cmp(&(b, y.range.start)));
    let mut end = (PathBuf::new(), 0);
    planned.retain(|(path, _, edit)| {
        let free = *path != end.0 || edit.range.start >= end.1;
        if free {
            end = (path.clone(), edit.range.end);
        }
        free
    });
    // What failed once would fail again.
    planned.retain(|(_, name, edit)| {
        !dropped
            .iter()
            .any(|(file, old)| file == name && old.rule == edit.rule && old.what == edit.what)
    });
    Ok(planned)
}

/// Applies the edits that Cargo accepts. Returns those, and the others.
#[allow(clippy::type_complexity)]
pub(crate) fn try_edits(
    cargo: &Cargo,
    mut planned: Vec<Planned>,
) -> Result<(Vec<(String, Edit)>, Vec<(String, Edit)>)> {
    let sources: BTreeMap<PathBuf, String> = planned
        .iter()
        .map(|(path, _, _)| Ok((path.clone(), fs::read_to_string(path)?)))
        .collect::<Result<_>>()?;
    let mut keep = vec![true; planned.len()];
    write_edits(&sources, &planned, &keep)?;
    if cargo.check().is_err() {
        // Something in there is wrong. Add the edits by halves, down to single ones.
        keep.fill(false);
        let mut queue = Vec::new();
        queue.push(0..planned.len());
        while let Some(range) = queue.pop() {
            keep[range.clone()].fill(true);
            write_edits(&sources, &planned, &keep)?;
            if cargo.check().is_ok() {
                continue;
            }
            keep[range.clone()].fill(false);
            if range.len() > 1 {
                let middle = range.start + range.len() / 2;
                queue.push(middle..range.end);
                queue.push(range.start..middle);
            } else if let Some(other) = planned[range.start].2.otherwise.take() {
                let edit = &mut planned[range.start].2;
                edit.what.push_str(&format!(", as `{other}`"));
                edit.text = other;
                queue.push(range);
            }
        }
        write_edits(&sources, &planned, &keep)?;
    }
    let (mut kept, mut dropped) = (Vec::new(), Vec::new());
    for ((_, name, edit), keep) in planned.into_iter().zip(keep) {
        if keep {
            kept.push((name, edit));
        } else {
            dropped.push((name, edit));
        }
    }
    Ok((kept, dropped))
}

/// Removes dependencies on procedural-macro crates that nothing needs any more,
/// and the `derive` feature of the others.
fn drop_macro_dependencies(cargo: &Cargo) -> Result<Vec<String>> {
    let metadata = cargo.metadata()?;
    let mut removed = Vec::new();
    for dependency in tree::direct_dependencies(&metadata) {
        if !dependency.proc_macro {
            continue;
        }
        let mut undo = Undo::default();
        undo.remember(&cargo.dir.join("Cargo.toml"));
        for path in source_files(&cargo.dir) {
            let source = fs::read_to_string(&path)?;
            let edits = imports_of(&source, &dependency.name);
            if !edits.is_empty() {
                undo.write(&path, replace(&source, edits))?;
            }
        }
        cargo.edit_manifest(|document| remove_dependency(document, &dependency.name))?;
        if cargo.check().is_ok() {
            removed.push(dependency.name);
        } else {
            undo.undo()?;
        }
    }
    let old = cargo.edit_manifest(remove_derive_features)?;
    let new = fs::read_to_string(cargo.dir.join("Cargo.toml"))?;
    if new != old {
        if cargo.check().is_ok() {
            removed.push("a `derive` feature".to_owned());
        } else {
            cargo.restore_manifest(&old)?;
        }
    }
    Ok(removed)
}

fn imports_of(source: &str, name: &str) -> Vec<(Range<usize>, String)> {
    struct Imports<'a>(&'a str, Vec<(Range<usize>, String)>);
    impl<'ast> Visit<'ast> for Imports<'_> {
        fn visit_item_use(&mut self, item: &'ast syn::ItemUse) {
            if matches!(&item.tree, syn::UseTree::Path(path) if path.ident == self.0) {
                self.1.push((item.span().byte_range(), String::new()));
            }
        }
        fn visit_item_extern_crate(&mut self, item: &'ast syn::ItemExternCrate) {
            if item.ident == self.0 {
                self.1.push((item.span().byte_range(), String::new()));
            }
        }
    }
    let mut imports = Imports(name, Vec::new());
    if let Ok(file) = syn::parse_file(source) {
        imports.visit_file(&file);
    }
    imports.1
}

fn dependency_tables(document: &mut DocumentMut, mut each: impl FnMut(&mut dyn TableLike)) {
    if let Some(table) = document
        .get_mut("dependencies")
        .and_then(|t| t.as_table_like_mut())
    {
        each(table);
    }
    if let Some(targets) = document
        .get_mut("target")
        .and_then(|t| t.as_table_like_mut())
    {
        for (_, target) in targets.iter_mut() {
            if let Some(table) = target
                .as_table_like_mut()
                .and_then(|t| t.get_mut("dependencies"))
                .and_then(|t| t.as_table_like_mut())
            {
                each(table);
            }
        }
    }
}

fn retain_features(document: &mut DocumentMut, keep: impl Fn(&str) -> bool) {
    if let Some(features) = document
        .get_mut("features")
        .and_then(|f| f.as_table_like_mut())
    {
        for (_, list) in features.iter_mut() {
            if let Some(list) = list.as_array_mut() {
                list.retain(|entry| entry.as_str().is_none_or(&keep));
            }
        }
    }
}

fn remove_dependency(document: &mut DocumentMut, name: &str) {
    let mut keys = Vec::new();
    dependency_tables(document, |table| {
        let found: Vec<String> = table
            .iter()
            .map(|(key, _)| key.to_owned())
            .filter(|key| key.replace('-', "_") == name)
            .collect();
        for key in found {
            table.remove(&key);
            keys.push(key);
        }
    });
    retain_features(document, |entry| {
        !keys.iter().any(|key| {
            entry == key
                || entry.strip_prefix("dep:") == Some(key)
                || entry
                    .split_once('/')
                    .is_some_and(|(of, _)| of.trim_end_matches('?') == key)
        })
    });
    // An optional dependency is a feature by the same name, and someone may ask for it.
    let features = document
        .entry("features")
        .or_insert(toml_edit::Item::Table(Default::default()));
    if let Some(features) = features.as_table_like_mut() {
        for key in keys {
            if !features.contains_key(&key) {
                features.insert(&key, toml_edit::value(toml_edit::Array::new()));
            }
        }
    }
}

fn remove_derive_features(document: &mut DocumentMut) {
    dependency_tables(document, |table| {
        for (_, spec) in table.iter_mut() {
            if let Some(features) = spec
                .as_table_like_mut()
                .and_then(|t| t.get_mut("features"))
                .and_then(|f| f.as_array_mut())
            {
                features.retain(|feature| feature.as_str() != Some("derive"));
            }
        }
    });
    retain_features(document, |entry| !entry.ends_with("/derive"));
}

fn write_edits(
    sources: &BTreeMap<PathBuf, String>,
    planned: &[(PathBuf, String, Edit)],
    keep: &[bool],
) -> Result<()> {
    for (path, source) in sources {
        let chosen: Vec<&Edit> = planned
            .iter()
            .zip(keep)
            .filter(|((of, _, _), keep)| **keep && of == path)
            .map(|((_, _, edit), _)| edit)
            .collect();
        // An untouched file keeps its time, so Cargo doesn't check its crate again.
        let new = apply(source, &chosen);
        if fs::read_to_string(path).ok().as_ref() != Some(&new) {
            fs::write(path, new)?;
        }
    }
    Ok(())
}

/// Applies edits that don't overlap. Of two that do, the first wins.
pub fn apply(source: &str, edits: &[&Edit]) -> String {
    let mut sorted = edits.to_vec();
    sorted.sort_by_key(|edit| edit.range.start);
    let mut out = String::with_capacity(source.len());
    let mut at = 0;
    for edit in sorted {
        if edit.range.start < at {
            continue;
        }
        out.push_str(&source[at..edit.range.start]);
        out.push_str(&edit.text);
        at = edit.range.end;
    }
    out.push_str(&source[at..]);
    out
}

/// Every edit that a file could take. `folder` is where the file is.
pub fn edits(source: &str, folder: &Path) -> Vec<Edit> {
    // syn drops a byte order mark and a `#!` line, which would shift every position.
    let shebang = source.starts_with("#!") && !source[2..].trim_start().starts_with('[');
    if source.starts_with('\u{feff}') || shebang {
        return Vec::new();
    }
    let Ok(file) = syn::parse_file(source) else {
        return Vec::new();
    };
    let mut fixer = Fixer {
        source,
        folder,
        edits: Vec::new(),
        local_uses: Vec::new(),
        random_state: source.contains("RandomState"),
        orders: Vec::new(),
    };
    for item in &file.items {
        if let syn::Item::Impl(block) = item {
            if block
                .trait_
                .as_ref()
                .is_some_and(|(_, path, _)| path.is_ident("Ord"))
            {
                fixer.orders.push(block.clone());
            }
        }
    }
    fixer.visit_file(&file);
    fixer.static_muts(&file);
    fixer.edits
}

/// A file as `include!` takes it, with the files that it includes itself.
fn included(path: &Path, depth: usize) -> Option<String> {
    let text = fs::read_to_string(path).ok().filter(|_| depth < 8)?;
    let mut out = String::new();
    for line in text.lines() {
        let start = line.trim_start();
        let inner = start
            .strip_prefix("include!(\"")
            .and_then(|rest| rest.strip_suffix("\");"));
        if let Some(name) = inner {
            out.push_str(&included(&path.parent()?.join(name), depth + 1)?);
        } else if !start.starts_with("//!") && !start.starts_with("#![") {
            // Attributes and comments of the file as a whole can't go inside another.
            out.push_str(line);
            out.push('\n');
        }
    }
    Some(out)
}

/// Whether code, and not only a comment, still includes a file.
fn still_includes(text: &str) -> bool {
    text.lines()
        .any(|l| !l.trim_start().starts_with("//") && l.contains("include!("))
}

/// `self` as a value in a body, which becomes `(*self)`.
fn selves(tokens: proc_macro2::TokenStream, edits: &mut Vec<(Range<usize>, String)>) {
    for tree in tokens {
        match tree {
            proc_macro2::TokenTree::Group(group) => selves(group.stream(), edits),
            proc_macro2::TokenTree::Ident(word) if word == "self" => {
                edits.push((word.span().byte_range(), "(*self)".to_owned()));
            }
            _ => {}
        }
    }
}

struct Fixer<'a> {
    source: &'a str,
    folder: &'a Path,
    edits: Vec<Edit>,
    /// For each enclosing block, the names that its `use`s bring in, with their full paths.
    local_uses: Vec<BTreeMap<String, String>>,
    /// Whether the file names `RandomState`.
    random_state: bool,
    /// The file's impls of `Ord`.
    orders: Vec<syn::ItemImpl>,
}

impl Fixer<'_> {
    fn text(&self, node: &impl Spanned) -> &str {
        &self.source[node.span().byte_range()]
    }

    fn push(
        &mut self,
        rule: &'static str,
        line: usize,
        range: Range<usize>,
        text: String,
        what: impl Into<String>,
    ) {
        self.edits.push(Edit {
            rule,
            line,
            range,
            text,
            otherwise: None,
            what: what.into(),
        });
    }

    /// A node's range, with the rest of its lines if it is alone on them.
    fn whole_lines(&self, range: Range<usize>) -> Range<usize> {
        let start = self.source[..range.start].rfind('\n').map_or(0, |i| i + 1);
        let end = self.source[range.end..]
            .find('\n')
            .map_or(self.source.len(), |i| range.end + i + 1);
        let alone = self.source[start..range.start].trim().is_empty()
            && self.source[range.end..end].trim().is_empty();
        if alone {
            start..end
        } else {
            range
        }
    }
}

/// `E as *const [A] as .. as *const [B]`: E, the last pointer type, and B.
fn slice_cast(expression: &syn::Expr) -> Option<(&syn::Expr, &syn::TypePtr, &syn::Type)> {
    let syn::Expr::Cast(cast) = expression else {
        return None;
    };
    let syn::Type::Ptr(pointer) = &*cast.ty else {
        return None;
    };
    let syn::Type::Slice(slice) = &*pointer.elem else {
        return None;
    };
    let mut inner = &*cast.expr;
    if let syn::Expr::Cast(_) = inner {
        inner = slice_cast(inner)?.0;
    }
    Some((inner, pointer, &slice.elem))
}

/// Comparisons of `self` with a parameter by an operator, with the method each one calls.
struct Operators<'a> {
    source: &'a str,
    found: Vec<(Range<usize>, &'static str, String)>,
}

impl<'ast> Visit<'ast> for Operators<'_> {
    fn visit_expr_binary(&mut self, binary: &'ast syn::ExprBinary) {
        let method = match binary.op {
            syn::BinOp::Lt(_) => "lt",
            syn::BinOp::Le(_) => "le",
            syn::BinOp::Gt(_) => "gt",
            syn::BinOp::Ge(_) => "ge",
            _ => return visit::visit_expr_binary(self, binary),
        };
        let name = |expression: &syn::Expr| -> Option<String> {
            let inner = match expression {
                syn::Expr::Unary(unary) => &*unary.expr,
                other => other,
            };
            match inner {
                syn::Expr::Path(path) => path.path.get_ident().map(ToString::to_string),
                _ => None,
            }
        };
        let (Some(left), Some(right)) = (name(&binary.left), name(&binary.right)) else {
            return visit::visit_expr_binary(self, binary);
        };
        if left != "self" && right != "self" {
            return;
        }
        let deref = |e: &syn::Expr| matches!(e, syn::Expr::Unary(_));
        if deref(&binary.left) != deref(&binary.right) {
            return;
        }
        let range = binary.span().byte_range();
        debug_assert!(range.end <= self.source.len());
        self.found
            .push((range, method, format!("{left}.r2r_{method}({right})")));
    }
}

/// The places where a method is called by one of some names.
struct Calls<'a> {
    names: &'a [&'a str],
    /// Whether only calls on or with `self` count.
    on_self: bool,
    found: Vec<Range<usize>>,
}

impl<'ast> Visit<'ast> for Calls<'_> {
    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        let is_self =
            |e: &syn::Expr| matches!(e, syn::Expr::Path(path) if path.path.is_ident("self"));
        // `other.ge(self)` compares the same two values as `self.le(other)`.
        let on_self = is_self(&call.receiver) || call.args.iter().any(is_self);
        if (on_self || !self.on_self) && self.names.iter().any(|name| call.method == *name) {
            self.found.push(call.method.span().byte_range());
        }
        visit::visit_expr_method_call(self, call);
    }
}

impl Fixer<'_> {
    /// If another method of the impl calls a `final` one, as a `clone` may call
    /// `clone_from`, deleting it could make the two call each other for ever.
    /// So all of them move to an impl of the type itself, and the calls follow.
    fn move_finals(&mut self, block: &syn::ItemImpl, name: &str, finals: &[&str]) -> bool {
        let functions = || {
            block.items.iter().filter_map(|item| match item {
                syn::ImplItem::Fn(function) => Some(function),
                _ => None,
            })
        };
        let is_final = |f: &syn::ImplItemFn| finals.iter().any(|name| f.sig.ident == *name);
        let written: Vec<String> = functions()
            .filter(|f| is_final(f))
            .map(|f| f.sig.ident.to_string())
            .collect();
        let names: Vec<&str> = written.iter().map(String::as_str).collect();
        // The body of a final method often calls the same method of a field, which stays.
        let mut found = Vec::new();
        let mut called = false;
        for function in functions() {
            let mut calls = Calls {
                names: &names,
                on_self: is_final(function),
                found: Vec::new(),
            };
            calls.visit_impl_item_fn(function);
            called |= !is_final(function) && !calls.found.is_empty();
            found.extend(calls.found);
        }
        if !called {
            return false;
        }
        let Some(first) = functions().find(|f| is_final(f)) else {
            return false;
        };

        let whole = block.span().byte_range();
        let mut edits: Vec<(Range<usize>, String)> = Vec::new();
        let rename = |range: &Range<usize>| {
            (
                range.clone(),
                format!("r2r_{}", &self.source[range.clone()]),
            )
        };
        let mut inherent = String::new();
        for function in functions() {
            let range = function.span().byte_range();
            let inside = found.iter().filter(|c| range.contains(&c.start));
            if is_final(function) {
                let mut renames: Vec<_> = inside
                    .map(rename)
                    .chain([rename(&function.sig.ident.span().byte_range())])
                    .collect();
                for (place, _) in &mut renames {
                    *place = place.start - range.start..place.end - range.start;
                }
                inherent.push_str("    ");
                inherent.push_str(&replace(&self.source[range.clone()], renames));
                inherent.push('\n');
                edits.push((self.whole_lines(range), String::new()));
            } else {
                edits.extend(inside.map(rename));
            }
        }
        for (place, _) in &mut edits {
            *place = place.start - whole.start..place.end - whole.start;
        }
        let generics = if block.generics.params.is_empty() {
            String::new()
        } else {
            self.source[block.generics.span().byte_range()].to_owned()
        };
        let bounds = block
            .generics
            .where_clause
            .as_ref()
            .map_or("", |clause| &self.source[clause.span().byte_range()]);
        let text = format!(
            "{}\n\n#[allow(dead_code)]\nimpl{generics} {} {bounds} {{\n{inherent}}}",
            replace(&self.source[whole.clone()], edits),
            self.text(&*block.self_ty),
        );
        let line = first.sig.span().start().line;
        self.push(
            "S014",
            line,
            whole,
            text,
            format!(
                "moved `{name}::{}` to a method of the type",
                written.join("`, `")
            ),
        );
        true
    }
}

impl Fixer<'_> {
    /// `Ord::cmp` may be written with `<`, which calls the type's own `lt`. If that
    /// goes, the trait's `lt` calls `partial_cmp`, which may call `cmp` again. So the
    /// type keeps its comparisons as methods, and `cmp` calls those.
    fn move_comparisons(&mut self, block: &syn::ItemImpl, name: &str) -> bool {
        if name != "PartialOrd" {
            return false;
        }
        let target = self.text(&*block.self_ty).to_owned();
        let Some(order) = self
            .orders
            .iter()
            .find(|order| self.source[order.self_ty.span().byte_range()] == target)
            .cloned()
        else {
            return false;
        };
        let mut operators = Operators {
            source: self.source,
            found: Vec::new(),
        };
        operators.visit_item_impl(&order);
        let written: Vec<&syn::ImplItemFn> = block
            .items
            .iter()
            .filter_map(|item| match item {
                syn::ImplItem::Fn(f)
                    if ["lt", "le", "gt", "ge"].iter().any(|m| f.sig.ident == *m) =>
                {
                    Some(f)
                }
                _ => None,
            })
            .collect();
        operators
            .found
            .retain(|(_, method, _)| written.iter().any(|f| f.sig.ident == *method));
        if operators.found.is_empty() {
            return false;
        }

        let (one, two) = (block.span().byte_range(), order.span().byte_range());
        let whole = one.start.min(two.start)..one.end.max(two.end);
        let mut edits: Vec<(Range<usize>, String)> = operators
            .found
            .iter()
            .map(|(range, _, text)| (range.clone(), text.clone()))
            .collect();
        let mut inherent = String::new();
        for function in &written {
            let range = function.span().byte_range();
            let mut calls = Calls {
                names: &["lt", "le", "gt", "ge"],
                on_self: true,
                found: Vec::new(),
            };
            calls.visit_impl_item_fn(function);
            let renames = calls
                .found
                .iter()
                .chain([&function.sig.ident.span().byte_range()])
                .map(|r| {
                    (
                        r.start - range.start..r.end - range.start,
                        format!("r2r_{}", &self.source[r.clone()]),
                    )
                })
                .collect();
            inherent.push_str("    ");
            inherent.push_str(&replace(&self.source[range.clone()], renames));
            inherent.push('\n');
            edits.push((self.whole_lines(range), String::new()));
        }
        let generics = if block.generics.params.is_empty() {
            String::new()
        } else {
            self.source[block.generics.span().byte_range()].to_owned()
        };
        let bounds = block
            .generics
            .where_clause
            .as_ref()
            .map_or("", |clause| &self.source[clause.span().byte_range()]);
        edits.push((
            one.end..one.end,
            format!("\n\n#[allow(dead_code)]\nimpl{generics} {target} {bounds} {{\n{inherent}}}"),
        ));
        for (place, _) in &mut edits {
            *place = place.start - whole.start..place.end - whole.start;
        }
        let text = replace(&self.source[whole.clone()], edits);
        let line = written[0].sig.span().start().line;
        self.push(
            "S014",
            line,
            whole,
            text,
            "moved the comparisons to methods of the type, since `Ord::cmp` uses them",
        );
        true
    }

    /// `let p: *const [u8] = ..;` that only the `debug_assert!` after it reads.
    fn unused_but_asserted(&mut self, block: &syn::Block) {
        for pair in block.stmts.windows(2) {
            let (syn::Stmt::Local(local), syn::Stmt::Macro(assert)) = (&pair[0], &pair[1]) else {
                continue;
            };
            let syn::Pat::Type(pattern) = &local.pat else {
                continue;
            };
            let (syn::Pat::Ident(name), syn::Type::Ptr(pointer)) = (&*pattern.pat, &*pattern.ty)
            else {
                continue;
            };
            let name = name.ident.to_string();
            let after = &self.source
                [assert.span().byte_range().end..block.brace_token.span.close().byte_range().start];
            if assert.mac.path.is_ident("debug_assert") && !after.contains(&name) {
                let range = local.span().byte_range().start..assert.span().byte_range().end;
                self.push(
                    "S015",
                    pointer.span().start().line,
                    self.whole_lines(range),
                    String::new(),
                    format!("deleted `{name}`, which only a `debug_assert!` read"),
                );
            }
        }
    }

    /// `static mut X: T` as a static cell that is `Sync` by an unsafe impl, which
    /// is what `static mut` promises too. Each use of X becomes a place in it.
    fn static_muts(&mut self, file: &syn::File) {
        struct Statics(Vec<syn::ItemStatic>);
        impl<'ast> Visit<'ast> for Statics {
            fn visit_item_static(&mut self, item: &'ast syn::ItemStatic) {
                if matches!(item.mutability, syn::StaticMutability::Mut(_)) {
                    self.0.push(item.clone());
                }
            }
        }
        struct Uses<'a>(&'a str, Vec<Range<usize>>);
        impl<'ast> Visit<'ast> for Uses<'_> {
            fn visit_expr_path(&mut self, path: &'ast syn::ExprPath) {
                if path.path.is_ident(self.0) {
                    self.1.push(path.span().byte_range());
                }
            }
            fn visit_macro(&mut self, invocation: &'ast syn::Macro) {
                let names = BTreeMap::from([(self.0.to_owned(), String::new())]);
                let mut found = Vec::new();
                uses_of(invocation.tokens.clone(), &names, &mut found);
                self.1.extend(found.into_iter().map(|(range, _)| range));
            }
        }
        let mut statics = Statics(Vec::new());
        statics.visit_file(file);
        // One at a time, as each edit covers the whole file.
        let Some(item) = statics.0.first() else {
            return;
        };
        let name = item.ident.to_string();
        let mut uses = Uses(&name, Vec::new());
        uses.visit_file(file);
        let cell = format!("R2r{}", name.to_lowercase());
        let ty = self.text(&*item.ty).to_owned();
        let value = self.text(&*item.expr).to_owned();
        let mut edits: Vec<(Range<usize>, String)> = uses
            .1
            .into_iter()
            .map(|range| (range, format!("(*{name}.0.get())")))
            .collect();
        let whole = item.span().byte_range();
        let head = item.static_token.span().byte_range().start;
        edits.push((
            head..whole.end,
            format!("static {name}: {cell} = {cell}(core::cell::UnsafeCell::new({value}));"),
        ));
        edits.push((
            whole.start..whole.start,
            format!("#[allow(non_camel_case_types)]\nstruct {cell}(core::cell::UnsafeCell<{}>);\n// SAFETY: as for the `static mut` that this was: each use is in an unsafe block.\nunsafe impl Sync for {cell} {{}}\n", static_references(&ty)),
        ));
        let text = replace(self.source, edits);
        self.push(
            "S001",
            item.span().start().line,
            0..self.source.len(),
            text,
            format!("wrote `static mut {name}` as a static cell"),
        );
    }
}

/// A static's type may leave out `'static`, and a struct's field may not.
fn static_references(ty: &str) -> String {
    let mut out = String::new();
    let mut rest = ty;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..=at]);
        rest = &rest[at + 1..];
        if !rest.trim_start().starts_with('\'') {
            out.push_str("'static ");
        }
    }
    out.push_str(rest);
    out
}

impl<'ast> Visit<'ast> for Fixer<'_> {
    fn visit_attribute(&mut self, attribute: &'ast syn::Attribute) {
        // It only tells a debugger how to show a type.
        if attribute.path().is_ident("debugger_visualizer") {
            let line = attribute.path().span().start().line;
            let range = self.whole_lines(attribute.span().byte_range());
            self.push(
                "S008",
                line,
                range,
                String::new(),
                "deleted `debugger_visualizer`",
            );
        }
    }

    fn visit_item_impl(&mut self, block: &'ast syn::ItemImpl) {
        if let (Some(_), syn::Type::TraitObject(object)) = (&block.trait_, &*block.self_ty) {
            // `&dyn A` instead: the methods then get a reference to that reference.
            let start = block.self_ty.span().byte_range().start;
            let whole = block.span().byte_range();
            let mut inside = vec![(
                block.self_ty.span().byte_range(),
                format!("&({})", self.text(object)),
            )];
            for item in &block.items {
                if let syn::ImplItem::Fn(function) = item {
                    selves(function.block.to_token_stream(), &mut inside);
                }
            }
            let edits = inside
                .into_iter()
                .map(|(range, text)| (range.start - whole.start..range.end - whole.start, text))
                .collect();
            let text = replace(&self.source[whole.clone()], edits);
            let line = self.source[..start].matches('\n').count() + 1;
            self.push(
                "S016",
                line,
                whole,
                text,
                "wrote an impl for a `dyn` for a reference to it",
            );
            return;
        }
        if let Some((_, path, _)) = &block.trait_ {
            let name = path
                .segments
                .last()
                .map(|s| s.ident.to_string())
                .unwrap_or_default();
            let finals = FINAL_METHODS
                .iter()
                .find(|(of, _)| *of == name)
                .map_or(&[][..], |(_, methods)| *methods);
            let moved =
                self.move_finals(block, &name, finals) || self.move_comparisons(block, &name);
            for item in &block.items {
                let syn::ImplItem::Fn(function) = item else {
                    continue;
                };
                let method = function.sig.ident.to_string();
                if !moved && finals.contains(&method.as_str()) {
                    let line = function.sig.span().start().line;
                    let range = self.whole_lines(function.span().byte_range());
                    self.push(
                        "S014",
                        line,
                        range,
                        String::new(),
                        format!("deleted `{name}::{method}`, so the trait's own is used"),
                    );
                }
                if is_text_or_slice(&block.self_ty) {
                    if let Some(ty) = self_associated_result(&function.sig) {
                        if self.text(ty) == "Self::Owned" {
                            let owned = match &*block.self_ty {
                                syn::Type::Slice(slice) => {
                                    format!("Vec<{}>", self.text(&slice.elem))
                                }
                                _ => "String".to_owned(),
                            };
                            let what = format!("wrote `{owned}` for `Self::Owned`");
                            self.push(
                                "S018",
                                ty.span().start().line,
                                ty.span().byte_range(),
                                owned.clone(),
                                what,
                            );
                            let module = if owned == "String" { "string" } else { "vec" };
                            if let Some(edit) = self.edits.last_mut() {
                                edit.otherwise = Some(format!("alloc::{module}::{owned}"));
                            }
                        }
                    }
                }
            }
        }
        visit::visit_item_impl(self, block);
    }

    fn visit_item_foreign_mod(&mut self, block: &'ast syn::ItemForeignMod) {
        if block.unsafety.is_none() {
            let start = block.abi.extern_token.span().byte_range().start;
            self.push(
                "S023",
                block.span().start().line,
                start..start,
                "unsafe ".to_owned(),
                "wrote `unsafe extern`",
            );
        }
        visit::visit_item_foreign_mod(self, block);
    }

    fn visit_item_use(&mut self, item: &'ast syn::ItemUse) {
        let mut names = BTreeMap::new();
        crate::rules::collect_use("", &item.tree, &mut names);
        if names.len() == 1 && names.contains_key("ONCE_INIT") {
            if let Some(at) = self.text(item).rfind("ONCE_INIT") {
                let start = item.span().byte_range().start + at;
                let line = self.source[..start].matches('\n').count() + 1;
                self.push(
                    "S024",
                    line,
                    start..start + "ONCE_INIT".len(),
                    "Once as R2rOnce".to_owned(),
                    "imported `Once` for `ONCE_INIT`",
                );
            }
        }
    }

    fn visit_expr_path(&mut self, path: &'ast syn::ExprPath) {
        if path
            .path
            .segments
            .last()
            .is_some_and(|s| s.ident == "ONCE_INIT")
        {
            self.push(
                "S024",
                path.span().start().line,
                path.span().byte_range(),
                if path.path.segments.len() == 1 {
                    "R2rOnce::new()".to_owned()
                } else {
                    self.text(path).replace("ONCE_INIT", "Once::new()")
                },
                "wrote `Once::new()` for `ONCE_INIT`",
            );
        }
        visit::visit_expr_path(self, path);
    }

    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        if let (true, syn::Expr::Path(path)) = (self.random_state, &*call.func) {
            let segments = &path.path.segments;
            let n = segments.len();
            if n >= 2
                && ["HashMap", "HashSet"]
                    .iter()
                    .any(|t| segments[n - 2].ident == *t)
            {
                let head = self.source
                    [path.span().byte_range().start..segments[n - 1].span().byte_range().start]
                    .to_owned();
                let line = call.span().start().line;
                let new = match (
                    segments[n - 1].ident.to_string().as_str(),
                    call.args.first(),
                ) {
                    ("new", None) => Some(format!("{head}default()")),
                    ("with_capacity", Some(size)) => Some(format!(
                        "{head}with_capacity_and_hasher({}, Default::default())",
                        self.text(size)
                    )),
                    _ => None,
                };
                if let Some(new) = new {
                    self.push(
                        "S035",
                        line,
                        call.span().byte_range(),
                        new,
                        "made a map with the hasher that its type names",
                    );
                }
            }
        }
        visit::visit_expr_call(self, call);
    }

    fn visit_abi(&mut self, abi: &'ast syn::Abi) {
        if let Some(name) = &abi.name {
            if name.value() == "system" {
                self.push(
                    "S009",
                    abi.span().start().line,
                    name.span().byte_range(),
                    "\"C\"".to_owned(),
                    "wrote `extern \"C\"`, which is the same ABI on x86-64",
                );
            }
        }
    }

    fn visit_expr_reference(&mut self, reference: &'ast syn::ExprReference) {
        // `&*(slice as *const [A] as *const [B])`, or the same with `mut`.
        if let syn::Expr::Unary(unary) = &*reference.expr {
            let (function, pointer_of) = match reference.mutability {
                Some(_) => ("from_raw_parts_mut", "as_mut_ptr"),
                None => ("from_raw_parts", "as_ptr"),
            };
            if let (syn::UnOp::Deref(_), syn::Expr::Paren(paren)) = (&unary.op, &*unary.expr) {
                if let Some((slice, pointer, element)) = slice_cast(&paren.expr) {
                    // The slice is named twice in the result, so it has to be a plain name.
                    if matches!(slice, syn::Expr::Path(_)) {
                        let slice = self.text(slice);
                        let text = format!(
                            "core::slice::{function}({slice}.{pointer_of}().cast::<{}>(), {slice}.len())",
                            self.text(element)
                        );
                        self.push(
                            "S015",
                            pointer.span().start().line,
                            reference.span().byte_range(),
                            text,
                            "wrote the cast of a slice pointer as `from_raw_parts`",
                        );
                    }
                }
            }
        }
        visit::visit_expr_reference(self, reference);
    }

    fn visit_block(&mut self, block: &'ast syn::Block) {
        self.unused_but_asserted(block);
        self.local_uses.push(block_uses(block));
        visit::visit_block(self, block);
        self.local_uses.pop();
    }

    fn visit_macro(&mut self, invocation: &'ast syn::Macro) {
        let name = invocation.path.segments.last().map(|s| s.ident.to_string());
        let line = invocation.span().start().line;
        match name.as_deref() {
            Some("include_bytes") => {
                if let Ok(path) = invocation.parse_body::<syn::LitStr>() {
                    if let Ok(bytes) = fs::read(self.folder.join(path.value())) {
                        if !bytes.is_empty() && bytes.len() <= MAX_INCLUDED_BYTES {
                            let mut text = format!("&[{}u8", bytes[0]);
                            for byte in &bytes[1..] {
                                let _ = write!(text, ", {byte}");
                            }
                            text.push(']');
                            self.push(
                                "S006",
                                line,
                                invocation.span().byte_range(),
                                text,
                                format!("wrote the {} bytes of the file as an array", bytes.len()),
                            );
                        }
                    }
                }
            }
            Some("include") => {
                if let Ok(path) = invocation.parse_body::<syn::LitStr>() {
                    if let Some(text) = included(&self.folder.join(path.value()), 0) {
                        let mut range = invocation.span().byte_range();
                        let is_items =
                            syn::parse_file(&text).is_ok_and(|file| !file.items.is_empty());
                        if is_items && self.source[range.end..].starts_with(';') {
                            range.end += 1;
                        }
                        if !still_includes(&text) {
                            self.push(
                                "S020",
                                line,
                                range,
                                text,
                                format!("wrote out `{}`", path.value()),
                            );
                        }
                    }
                }
            }
            Some("thread_local") => {
                let mut names = BTreeMap::new();
                for scope in &self.local_uses {
                    names.extend(scope.clone());
                }
                let mut found = Vec::new();
                uses_of(invocation.tokens.clone(), &names, &mut found);
                if !found.is_empty() {
                    // One edit for the whole call, so that it is kept or dropped as one.
                    let range = invocation.span().byte_range();
                    let mut text = String::new();
                    let mut at = range.start;
                    for (of, full) in found {
                        text.push_str(&self.source[at..of.start]);
                        text.push_str(&full);
                        at = of.end;
                    }
                    text.push_str(&self.source[at..range.end]);
                    self.push(
                        "S017",
                        line,
                        range,
                        text,
                        "wrote full paths in the `thread_local!`",
                    );
                }
            }
            _ => {}
        }
        visit::visit_macro(self, invocation);
    }
}

/// Moves a root such as `lib.rs` into `src/`, if it is a file with no modules of its own.
fn move_root(out: &Path, manifest: &Manifest, cargo: &Cargo) -> Result<Option<String>> {
    let Some(root) = manifest
        .lib_root
        .as_ref()
        .filter(|r| !r.starts_with("src/"))
    else {
        return Ok(None);
    };
    let from = out.join(root);
    let to = out.join("src/lib.rs");
    let source = fs::read_to_string(&from).with_context(|| format!("can't read {root}"))?;
    let alone = syn::parse_file(&source).is_ok_and(|file| {
        !file
            .items
            .iter()
            .any(|item| matches!(item, syn::Item::Mod(module) if module.content.is_none()))
    });
    let toml_path = out.join("Cargo.toml");
    let toml = fs::read_to_string(&toml_path)?;
    let written = format!("path = \"{root}\"");
    if !alone || to.exists() || toml.matches(&written).count() != 1 {
        return Ok(None);
    }
    fs::create_dir_all(out.join("src"))?;
    fs::rename(&from, &to)?;
    fs::write(&toml_path, toml.replace(&written, "path = \"src/lib.rs\""))?;
    if cargo.check().is_err() {
        fs::rename(&to, &from)?;
        fs::write(&toml_path, toml)?;
        return Ok(None);
    }
    Ok(Some(root.clone()))
}

fn copy_crate(from: &Path, to: &Path) -> Result<()> {
    let target = fs::canonicalize(
        to.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new(".")),
    )
    .ok()
    .and_then(|parent| Some(parent.join(to.file_name()?)));
    let walker = WalkDir::new(from).into_iter().filter_entry(|entry| {
        let skipped = entry.depth() == 1
            && [
                "target",
                ".git",
                ".cargo",
                "rust-toolchain",
                "rust-toolchain.toml",
            ]
            .iter()
            .any(|n| entry.file_name() == *n);
        // The copy may be inside the crate's own folder.
        !skipped && (target.is_none() || fs::canonicalize(entry.path()).ok() != target)
    });
    for entry in walker {
        let entry = entry?;
        let path = to.join(entry.path().strip_prefix(from)?);
        if entry.file_type().is_dir() {
            fs::create_dir_all(&path)?;
        } else if entry.file_type().is_file() {
            fs::copy(entry.path(), &path)
                .with_context(|| format!("can't copy {}", entry.path().display()))?;
        }
    }
    Ok(())
}

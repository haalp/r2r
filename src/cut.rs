//! Takes out of a ported tree what Rattle refused.
//!
//! The scanner only knows the rules that someone wrote down. This asks the
//! compiler instead: for each error, the smallest thing around it goes, if
//! Cargo can build the whole tree without it. What only existed for the sake
//! of that thing goes with it, up to a limit. What is lost is listed.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use syn::spanned::Spanned;
use syn::visit::{self, Visit};

use crate::cargo::{Cargo, Undo};
use crate::finding::Severity;
use crate::fix::{try_edits, Edit, Planned};
use crate::manifest::Manifest;
use crate::pin::replace;
use crate::scan::scan_crate_with;

/// How many things one removal may take with it. A crate that loses more than
/// this isn't a port of itself any more.
const MOST: usize = 24;

/// Rounds of following Cargo's errors from one removal to the next.
const DEPTH: usize = 8;

pub struct Report {
    pub repaired: Vec<(String, String)>,
    pub removed: Vec<(String, String)>,
    pub kept: Vec<(String, String)>,
}

impl Report {
    pub fn human(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "repaired {}, removed {} thing(s) that Rattle refused; {} that Cargo needs stay",
            self.repaired.len(),
            self.removed.len(),
            self.kept.len()
        );
        for (title, list) in [
            ("repaired", &self.repaired),
            ("REMOVED ", &self.removed),
            ("needed  ", &self.kept),
        ] {
            for (file, what) in list {
                let _ = writeln!(out, "  {title} {file}  {what}");
            }
        }
        out
    }
}

/// A line and a column, both counted from one.
type Place = (usize, usize);

/// Every place that Rattle's output names in an error, as a file, a line and a
/// column. An error inside a macro counts where the macro is called.
pub fn places(log: &str) -> Vec<(String, usize, usize)> {
    errors(log)
        .into_iter()
        .map(|(_, file, (line, column))| (file, line, column))
        .collect()
}

fn errors(log: &str) -> Vec<(String, String, Place)> {
    let place = |text: &str| -> Option<(String, Place)> {
        let mut parts = text.trim().rsplitn(3, ':');
        let (column, line, file) = (parts.next()?, parts.next()?, parts.next()?);
        Some((file.to_owned(), (line.parse().ok()?, column.parse().ok()?)))
    };
    let mut found: Vec<(String, String, Place)> = Vec::new();
    let mut error = None;
    for line in log.lines() {
        if let Some(message) = line.strip_prefix("error: ") {
            // Open goals are for a proof, and not a refusal.
            let refused = !message.contains("goals that proofs/")
                && !message.contains("no rule proves")
                && !message.contains("no proof can be generated")
                && !message.contains("this depends on itself, or on an item that has an error");
            error = refused.then_some(message);
        } else if let Some(message) = error {
            let place = match line.trim_start().strip_prefix("--> ") {
                Some(rest) => place(rest),
                None => line
                    .strip_prefix("note: in the macro call at ")
                    .and_then(place),
            };
            if let Some((file, place)) = place {
                let new = (message.to_owned(), file, place);
                if !found.contains(&new) {
                    found.push(new);
                }
            }
        }
    }
    found
}

pub fn cut(tree: &Path, log: &Path) -> Result<Report> {
    let tree = fs::canonicalize(tree)?;
    let text = fs::read_to_string(log).with_context(|| format!("can't read {}", log.display()))?;
    let cargo = Cargo {
        dir: tree.clone(),
        features: Vec::new(),
        default_features: true,
        target: Some(tree.join("target")),
    };
    if let Err(error) = cargo.check() {
        bail!("Cargo doesn't build the tree as it is, so no cut can be judged:\n{error}");
    }

    let mut report = Report {
        repaired: Vec::new(),
        removed: Vec::new(),
        kept: Vec::new(),
    };
    let mut by_file: BTreeMap<PathBuf, BTreeSet<Place>> = BTreeMap::new();
    let mut folders = BTreeSet::new();
    for (message, file, place) in errors(&text) {
        let path = tree.join(&file);
        if !path.is_file() || file.starts_with("external/") {
            continue;
        }
        if message.contains("a generic bound suggests but doesn't force") {
            if let Some(what) = name_the_trait(&cargo, &path, place)? {
                report.repaired.push((format!("{file}:{}", place.0), what));
                continue;
            }
        }
        if message.contains("`char` doesn't implement `TryFrom<u8>`") {
            if let Some(what) = byte_to_char(&cargo, &path, place)? {
                report.repaired.push((format!("{file}:{}", place.0), what));
                continue;
            }
        }
        if let Some((folder, _)) = file.split_once('/') {
            folders.insert(folder.to_owned());
        }
        by_file.entry(path).or_default().insert(place);
    }
    // Rattle stops at a crate's first errors, so what the scanner knows of the
    // same crates goes in the same round.
    let compiled: BTreeSet<PathBuf> = cargo.all_compiled_files()?.into_iter().collect();
    for folder in &folders {
        let dir = tree.join(folder);
        let features = features_in(&dir);
        for finding in scan_crate_with(&Manifest::load(&dir)?, &features, false)?.findings {
            let path = dir.join(&finding.file);
            if finding.severity == Severity::Blocker
                && finding.rule.starts_with('S')
                && compiled.contains(&path)
            {
                by_file.entry(path).or_default().insert((finding.line, 0));
            }
        }
    }

    // First the smallest thing around each error, all at once where that works.
    let planned = plan(&tree, &by_file)?;
    let (removed, mut left) = if planned.is_empty() {
        (Vec::new(), Vec::new())
    } else {
        try_edits(&cargo, planned)?
    };
    for (name, edit) in removed {
        report
            .removed
            .push((format!("{name}:{}", edit.line), edit.what));
    }
    // Then what is needed, together with what needs it.
    left.sort_by(|a, b| (&a.0, a.1.line).cmp(&(&b.0, b.1.line)));
    // Rattle refuses a crate for one thing as well as for ten, so once one has
    // to stay, taking out the rest of that crate gains nothing.
    let mut hopeless = BTreeSet::new();
    for (name, edit) in left {
        let folder = name.split('/').next().unwrap_or_default().to_owned();
        if hopeless.contains(&folder) {
            continue;
        }
        let place = (edit.line, edit.column);
        match cascade(&cargo, &tree, &tree.join(&name), place)? {
            Some(gone) => report.removed.extend(gone),
            None => {
                hopeless.insert(folder);
                report
                    .kept
                    .push((format!("{name}:{}", edit.line), edit.what));
            }
        }
    }
    Ok(report)
}

/// The features that the crate's `BUILD.bazel` turns on.
fn features_in(folder: &Path) -> Vec<String> {
    let text = fs::read_to_string(folder.join("BUILD.bazel")).unwrap_or_default();
    let list = text
        .split_once("crate_features = [")
        .and_then(|(_, rest)| rest.split_once(']'))
        .map_or("", |(list, _)| list);
    list.split(',')
        .map(|name| name.trim().trim_matches('"').to_owned())
        .filter(|name| !name.is_empty())
        .collect()
}

fn plan(tree: &Path, by_file: &BTreeMap<PathBuf, BTreeSet<Place>>) -> Result<Vec<Planned>> {
    let mut planned: Vec<Planned> = Vec::new();
    for (path, places) in by_file {
        let source = fs::read_to_string(path)?;
        let name = path.strip_prefix(tree)?.display().to_string();
        for place in places {
            let Some((range, what)) = around(&source, *place).pop() else {
                continue;
            };
            let overlaps = planned.iter().any(|(of, _, edit)| {
                of == path && edit.range.start < range.end && range.start < edit.range.end
            });
            if !overlaps {
                planned.push((
                    path.clone(),
                    name.clone(),
                    Edit {
                        rule: "CUT",
                        line: place.0,
                        column: place.1,
                        text: blank(&source[range.clone()]),
                        range,
                        otherwise: None,
                        what,
                    },
                ));
            }
        }
    }
    Ok(planned)
}

/// Blank lines keep the numbers of the other errors right.
fn blank(text: &str) -> String {
    "\n".repeat(text.matches('\n').count())
}

/// Removes the thing at a place, then whatever Cargo says broke by it, and so
/// on. Everything comes back if that doesn't end.
fn cascade(
    cargo: &Cargo,
    tree: &Path,
    path: &Path,
    place: Place,
) -> Result<Option<Vec<(String, String)>>> {
    let folder = path
        .strip_prefix(tree)
        .ok()
        .and_then(|p| p.components().next())
        .map(|first| tree.join(first));
    let package = folder
        .and_then(|folder| Manifest::load(&folder).ok())
        .map(|manifest| format!("{}@{}", manifest.name, manifest.version));
    let mut undo = Undo::default();
    let mut gone = Vec::new();
    let mut next = vec![(path.to_owned(), place.0, place.1)];
    for _ in 0..DEPTH {
        let mut by_file: BTreeMap<PathBuf, BTreeSet<Place>> = BTreeMap::new();
        for (path, line, column) in next {
            by_file.entry(path).or_default().insert((line, column));
        }
        let mut progress = false;
        for (path, places) in by_file {
            let inside = path
                .strip_prefix(tree)
                .is_ok_and(|p| !p.starts_with("target"));
            if !inside {
                continue;
            }
            let source = fs::read_to_string(&path)?;
            let name = path.strip_prefix(tree)?.display().to_string();
            let mut edits: Vec<(Range<usize>, String)> = Vec::new();
            for place in places {
                let Some((range, what)) = around(&source, place).pop() else {
                    continue;
                };
                if edits
                    .iter()
                    .any(|(r, _)| r.start < range.end && range.start < r.end)
                {
                    continue;
                }
                gone.push((format!("{name}:{}", place.0), what));
                edits.push((range.clone(), blank(&source[range])));
            }
            if !edits.is_empty() {
                progress = true;
                undo.write(&path, replace(&source, edits))?;
            }
        }
        if !progress || gone.len() > MOST {
            break;
        }
        // The crate by itself first: most cuts that can't work fail there.
        let mut errors = None;
        if let Some(package) = &package {
            errors = cargo.errors_of(Some(package))?;
        }
        if errors.is_none() {
            errors = cargo.errors()?;
        }
        match errors {
            None => return Ok(Some(gone)),
            // A failure that names no place, such as one of Cargo itself.
            Some(places) if places.is_empty() => break,
            Some(places) => next = places,
        }
    }
    undo.undo()?;
    Ok(None)
}

/// `Self::from(..)` in a trait can be a method of any trait above it. Rattle
/// wants to be told which, and Cargo knows whether a guess is right.
fn name_the_trait(cargo: &Cargo, path: &Path, place: Place) -> Result<Option<String>> {
    struct Traits<'a> {
        line: usize,
        source: &'a str,
        above: Vec<String>,
        body: Range<usize>,
    }
    impl<'ast> Visit<'ast> for Traits<'_> {
        fn visit_item_trait(&mut self, item: &'ast syn::ItemTrait) {
            let span = item.span();
            if (span.start().line..=span.end().line).contains(&self.line) {
                self.body = span.byte_range();
                for bound in &item.supertraits {
                    if let syn::TypeParamBound::Trait(bound) = bound {
                        let text = &self.source[bound.path.span().byte_range()];
                        self.above.push(text.to_owned());
                    }
                }
            }
        }
    }
    let source = fs::read_to_string(path)?;
    let Ok(file) = syn::parse_file(&source) else {
        return Ok(None);
    };
    let mut traits = Traits {
        line: place.0,
        source: &source,
        above: Vec::new(),
        body: 0..0,
    };
    traits.visit_file(&file);
    let line = source.lines().nth(place.0 - 1).unwrap_or_default();
    let Some(at) = line.char_indices().nth(place.1 - 1).map(|(at, _)| at) else {
        return Ok(None);
    };
    let Some(name) = line[at..].strip_prefix("Self::") else {
        return Ok(None);
    };
    let name: String = name
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    let old = format!("Self::{name}(");
    for above in traits.above {
        let mut undo = Undo::default();
        let body =
            source[traits.body.clone()].replace(&old, &format!("<Self as {above}>::{name}("));
        let new = replace(&source, vec![(traits.body.clone(), body)]);
        undo.write(path, new)?;
        if cargo.check().is_ok() {
            return Ok(Some(format!(
                "wrote `Self::{name}` as `<Self as {above}>::{name}`"
            )));
        }
        undo.undo()?;
    }
    Ok(None)
}

/// `char::try_from(byte)` never fails, and Rattle's library only has `from`.
fn byte_to_char(cargo: &Cargo, path: &Path, place: Place) -> Result<Option<String>> {
    struct Calls<'a>(&'a str, Place, Option<(Range<usize>, String)>);
    impl<'ast> Visit<'ast> for Calls<'_> {
        fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
            let start = call.func.span().start();
            let function = &self.0[call.func.span().byte_range()];
            if (start.line, start.column + 1) == self.1 && function.ends_with("char::try_from") {
                if let Some(byte) = call.args.first() {
                    let byte = &self.0[byte.span().byte_range()];
                    self.2 = Some((
                        call.span().byte_range(),
                        format!("Ok::<char, core::convert::Infallible>(char::from({byte}))"),
                    ));
                }
            }
            visit::visit_expr_call(self, call);
        }
    }
    let source = fs::read_to_string(path)?;
    let Ok(file) = syn::parse_file(&source) else {
        return Ok(None);
    };
    let mut calls = Calls(&source, place, None);
    calls.visit_file(&file);
    let Some(edit) = calls.2 else {
        return Ok(None);
    };
    let mut undo = Undo::default();
    undo.write(path, replace(&source, vec![edit]))?;
    if cargo.check().is_ok() {
        return Ok(Some(
            "wrote `char::try_from` of a byte as `char::from`".to_owned(),
        ));
    }
    undo.undo()?;
    Ok(None)
}

/// The things around a place that could go, from the outermost in.
fn around(source: &str, place: Place) -> Vec<(Range<usize>, String)> {
    let Ok(file) = syn::parse_file(source) else {
        return Vec::new();
    };
    let mut finder = Finder {
        source,
        place,
        around: Vec::new(),
    };
    finder.visit_file(&file);
    finder.around
}

struct Finder<'a> {
    source: &'a str,
    place: Place,
    around: Vec<(Range<usize>, String)>,
}

impl Finder<'_> {
    fn has(&self, node: &impl Spanned) -> bool {
        let span = node.span();
        (span.start().line..=span.end().line).contains(&self.place.0)
    }

    fn note(&mut self, node: &impl Spanned, what: String) {
        self.around.push((node.span().byte_range(), what));
    }

    fn text(&self, node: &impl Spanned) -> String {
        let text = &self.source[node.span().byte_range()];
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    /// One name out of `use a::{b, c}`, with its comma.
    fn leaf(&mut self, tree: &syn::UseTree) {
        match tree {
            syn::UseTree::Path(path) => self.leaf(&path.tree),
            syn::UseTree::Group(group) => {
                for pair in group.items.pairs() {
                    let item = pair.value();
                    let (start, end) = (item.span().start(), item.span().end());
                    // Columns are counted from zero in a span.
                    let at = (self.place.0, self.place.1.saturating_sub(1));
                    if (start.line, start.column) <= at && at < (end.line, end.column) {
                        let mut range = item.span().byte_range();
                        if let Some(comma) = pair.punct() {
                            range.end = comma.span().byte_range().end;
                        }
                        self.around
                            .push((range, format!("use {}", self.text(item))));
                        self.leaf(item);
                    }
                }
            }
            _ => {}
        }
    }
}

impl<'ast> Visit<'ast> for Finder<'_> {
    fn visit_item(&mut self, item: &'ast syn::Item) {
        if !self.has(item) {
            return;
        }
        match item {
            syn::Item::Impl(block) => {
                let target = self.text(&*block.self_ty);
                let what = match &block.trait_ {
                    Some((_, path, _)) => format!("impl {} for {target}", self.text(path)),
                    None => format!("impl {target}"),
                };
                self.note(item, what);
            }
            syn::Item::Fn(function) => self.note(item, format!("fn {}", function.sig.ident)),
            syn::Item::Const(constant) => self.note(item, format!("const {}", constant.ident)),
            syn::Item::Use(used) => {
                self.note(item, self.text(item));
                self.leaf(&used.tree);
            }
            syn::Item::Macro(call) if call.ident.is_none() => {
                self.note(item, self.text(item).chars().take(60).collect());
            }
            _ => {}
        }
        visit::visit_item(self, item);
    }

    fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
        if !self.has(item) {
            return;
        }
        match item {
            syn::ImplItem::Fn(function) => self.note(item, format!("fn {}", function.sig.ident)),
            syn::ImplItem::Const(constant) => self.note(item, format!("const {}", constant.ident)),
            syn::ImplItem::Macro(_) => {
                self.note(item, self.text(item).chars().take(60).collect());
            }
            _ => {}
        }
    }

    fn visit_foreign_item(&mut self, item: &'ast syn::ForeignItem) {
        if self.has(item) {
            match item {
                syn::ForeignItem::Fn(function) => {
                    self.note(item, format!("extern fn {}", function.sig.ident));
                }
                syn::ForeignItem::Static(value) => {
                    self.note(item, format!("extern static {}", value.ident));
                }
                _ => {}
            }
        }
    }

    fn visit_trait_item(&mut self, item: &'ast syn::TraitItem) {
        if !self.has(item) {
            return;
        }
        match item {
            syn::TraitItem::Fn(function) => {
                self.note(item, format!("fn {} of a trait", function.sig.ident));
            }
            syn::TraitItem::Const(constant) => {
                self.note(item, format!("const {} of a trait", constant.ident));
            }
            _ => {}
        }
    }

    // What is inside a function goes with the function.
    fn visit_block(&mut self, _: &'ast syn::Block) {}
}

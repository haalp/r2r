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
use crate::manifest::Manifest;
use crate::pin::replace;
use crate::rules::is_for_tests;
use crate::scan::{scan_crate_with, source_files};

/// How many things one removal may take with it. A crate that loses more than
/// this isn't a port of itself any more.
const MOST: usize = 24;

/// A crate gives everything back if more than one in this many of its functions
/// would go. What is left would only have its name.
const SHARE: usize = 20;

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
    // By crate: where Rattle's errors are, and then what the scanner knows. Rattle
    // stops at a crate's first errors, so both go in the same round.
    let mut by_crate: BTreeMap<String, Vec<At>> = BTreeMap::new();
    // From the end of each file, since a repair moves what is after it on its line.
    let mut found = errors(&text);
    found.sort_by(|a, b| (&a.1, b.2).cmp(&(&b.1, a.2)));
    for (message, file, place) in found {
        let path = tree.join(&file);
        let Some((folder, _)) = file.split_once('/').filter(|_| path.is_file()) else {
            continue;
        };
        // Its library compiled, and only a proof or a test is missing.
        if folder == "external" || is_compiled(&tree, folder) {
            continue;
        }
        let repair = if message.contains("lacks `const_eval = True`") {
            turn_on_const_eval(&tree.join(folder))?
        } else if message.contains("a generic bound suggests but doesn't force") {
            name_the_trait(&cargo, &path, place)?
        } else if message.contains("`char` doesn't implement `TryFrom<u8>`") {
            byte_to_char(&cargo, &path, place)?
        } else if message.contains("a type parameter can't be `str`, a slice or a `dyn`") {
            refer_once_more(&cargo, &path, place)?
        } else if message.contains("found `&ArcStr`") || message.contains("found `&ArcSlice<") {
            deref_first(&cargo, &path, place)?
        } else {
            None
        };
        match repair {
            Some(what) => report.repaired.push((format!("{file}:{}", place.0), what)),
            None => by_crate
                .entry(folder.to_owned())
                .or_default()
                .push((path, place.0, place.1)),
        }
    }
    let compiled: BTreeSet<PathBuf> = cargo.all_compiled_files()?.into_iter().collect();
    for (folder, places) in &mut by_crate {
        let dir = tree.join(folder);
        let features = features_in(&dir);
        for finding in scan_crate_with(&Manifest::load(&dir)?, &features, false)?.findings {
            let path = dir.join(&finding.file);
            if finding.severity == Severity::Blocker
                && finding.rule.starts_with('S')
                && compiled.contains(&path)
                && !places
                    .iter()
                    .any(|(of, line, _)| *of == path && *line == finding.line)
            {
                places.push((path, finding.line, 0));
            }
        }
    }

    for (folder, mut places) in by_crate {
        // Rattle builds a library without its tests, so those are left alone.
        places.retain(|(path, line, column)| {
            fs::read_to_string(path).is_ok_and(|source| !in_tests(&source, (*line, *column)))
        });
        let dir = tree.join(&folder);
        let before = functions(&dir);
        let hollow = || (before - functions(&dir).min(before)) * SHARE > before;
        if let Some((gone, undo)) = cascade(&cargo, &tree, places.clone())? {
            if hollow() {
                undo.undo()?;
                report
                    .kept
                    .push((folder, "the crate, which would lose too much".to_owned()));
            } else {
                report.removed.extend(gone);
            }
            continue;
        }
        // Rattle refuses a crate for one thing as well as for ten. So once one has
        // to stay, taking out the rest of the crate gains nothing, and it comes back.
        let mut done: Vec<Undo> = Vec::new();
        let mut removed = Vec::new();
        for (path, line, column) in places {
            // An earlier cut can have taken this along.
            let source = fs::read_to_string(&path)?;
            let Some((_, what)) = around(&source, (line, column)).pop() else {
                let empty = source
                    .lines()
                    .nth(line - 1)
                    .is_none_or(|l| l.trim().is_empty());
                if empty {
                    continue;
                }
                stays(
                    &tree,
                    &path,
                    line,
                    "something that can't be cut",
                    &mut report,
                );
                give_back(&mut done, &mut removed)?;
                break;
            };
            match cascade(&cargo, &tree, vec![(path.clone(), line, column)])? {
                Some((gone, undo)) => {
                    removed.extend(gone);
                    done.push(undo);
                }
                None => {
                    stays(&tree, &path, line, &what, &mut report);
                    give_back(&mut done, &mut removed)?;
                    break;
                }
            }
        }
        if hollow() {
            give_back(&mut done, &mut removed)?;
            report
                .kept
                .push((folder, "the crate, which would lose too much".to_owned()));
        }
        report.removed.extend(removed);
    }
    Ok(report)
}

fn is_compiled(tree: &Path, folder: &str) -> bool {
    let built = tree.join("bazel-bin").join(folder);
    fs::read_dir(built).is_ok_and(|files| {
        files
            .flatten()
            .any(|file| file.path().extension().is_some_and(|e| e == "rto"))
    })
}

/// How many functions the crate has outside of its tests.
fn functions(folder: &Path) -> usize {
    struct Count(usize);
    impl<'ast> Visit<'ast> for Count {
        fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
            if !is_for_tests(&item.attrs) {
                visit::visit_item_mod(self, item);
            }
        }
        fn visit_signature(&mut self, _: &'ast syn::Signature) {
            self.0 += 1;
        }
    }
    let mut count = Count(0);
    for path in source_files(folder) {
        if let Some(file) = fs::read_to_string(path)
            .ok()
            .and_then(|source| syn::parse_file(&source).ok())
        {
            count.visit_file(&file);
        }
    }
    count.0
}

fn in_tests(source: &str, place: Place) -> bool {
    struct Tests(Place, bool);
    impl<'ast> Visit<'ast> for Tests {
        fn visit_item(&mut self, item: &'ast syn::Item) {
            let attributes = match item {
                syn::Item::Mod(item) => &item.attrs,
                syn::Item::Fn(item) => &item.attrs,
                syn::Item::Macro(item) => &item.attrs,
                syn::Item::Use(item) => &item.attrs,
                syn::Item::ExternCrate(item) => &item.attrs,
                _ => return,
            };
            let span = item.span();
            if is_for_tests(attributes)
                && (span.start().line..=span.end().line).contains(&self.0 .0)
            {
                self.1 = true;
            }
            visit::visit_item(self, item);
        }
    }
    let mut tests = Tests(place, false);
    if let Ok(file) = syn::parse_file(source) {
        tests.visit_file(&file);
    }
    tests.1
}

/// A file, a line and a column.
type At = (PathBuf, usize, usize);

fn stays(tree: &Path, path: &Path, line: usize, what: &str, report: &mut Report) {
    let name = path.strip_prefix(tree).unwrap_or(path).display();
    report
        .kept
        .push((format!("{name}:{line}"), what.to_owned()));
}

fn give_back(done: &mut Vec<Undo>, removed: &mut Vec<(String, String)>) -> Result<()> {
    while let Some(undo) = done.pop() {
        undo.undo()?;
    }
    removed.clear();
    Ok(())
}

/// The folders of the tree's members. The crates under them are not members.
fn own_crates(tree: &Path) -> Vec<PathBuf> {
    fs::read_to_string(tree.join("Cargo.toml"))
        .ok()
        .and_then(|text| text.parse::<toml::Table>().ok())
        .and_then(|table| table.get("workspace")?.get("members")?.as_array().cloned())
        .into_iter()
        .flatten()
        .filter_map(|member| Some(tree.join(member.as_str()?)))
        .collect()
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

/// Blank lines keep the numbers of the other errors right.
fn blank(text: &str) -> String {
    "\n".repeat(text.matches('\n').count())
}

/// What went, by file and line, and how to bring it back.
type Cut = (Vec<(String, String)>, Undo);

/// Removes the thing at each place, then whatever Cargo says broke by it, and so
/// on. Everything comes back if that doesn't end.
fn cascade(cargo: &Cargo, tree: &Path, places: Vec<At>) -> Result<Option<Cut>> {
    let folder = places
        .first()
        .and_then(|(path, _, _)| path.strip_prefix(tree).ok())
        .and_then(|p| p.components().next())
        .map(|first| tree.join(first));
    let package = folder
        .and_then(|folder| Manifest::load(&folder).ok())
        .map(|manifest| format!("{}@{}", manifest.name, manifest.version));
    let own = own_crates(tree);
    let most = places.len() + MOST;
    let mut undo = Undo::default();
    let mut gone = Vec::new();
    let mut next = places;
    for _ in 0..DEPTH {
        let mut by_file: BTreeMap<PathBuf, BTreeSet<Place>> = BTreeMap::new();
        for (path, line, column) in next {
            by_file.entry(path).or_default().insert((line, column));
        }
        let mut progress = false;
        // The crate at the root is what all this is for, so nothing goes from it.
        let is_own = |path: &PathBuf| own.iter().any(|folder| path.starts_with(folder));
        if by_file.keys().any(is_own) {
            break;
        }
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
        if !progress || gone.len() > most {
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
            None => return Ok(Some((gone, undo))),
            // A failure that names no place, such as one of Cargo itself.
            Some(places) if places.is_empty() => break,
            Some(places) => next = places,
        }
    }
    undo.undo()?;
    Ok(None)
}

/// Rattle runs a constant's code only if the crate's rule says so.
fn turn_on_const_eval(folder: &Path) -> Result<Option<String>> {
    let path = folder.join("BUILD.bazel");
    let text = fs::read_to_string(&path).unwrap_or_default();
    let what = Some("turned on `const_eval`".to_owned());
    if text.contains("const_eval = True") {
        return Ok(what);
    }
    let Some(at) = text.rfind("    deps = [") else {
        return Ok(None);
    };
    fs::write(
        &path,
        format!("{}    const_eval = True,\n{}", &text[..at], &text[at..]),
    )?;
    Ok(what)
}

/// The type that Rust falls back to, written after each number that has none.
fn with_suffixes(tokens: proc_macro2::TokenStream) -> proc_macro2::TokenStream {
    use proc_macro2::{Group, Literal, TokenTree};
    tokens
        .into_iter()
        .map(|tree| match tree {
            TokenTree::Group(group) => {
                TokenTree::Group(Group::new(group.delimiter(), with_suffixes(group.stream())))
            }
            TokenTree::Literal(literal) => {
                let text = literal.to_string();
                let is_bare = text
                    .chars()
                    .all(|c| c.is_ascii_digit() || c == '.' || c == '_');
                let suffix = if text.contains('.') { "f64" } else { "i32" };
                match format!("{text}{suffix}").parse::<Literal>() {
                    Ok(new) if is_bare => TokenTree::Literal(new),
                    _ => TokenTree::Literal(literal),
                }
            }
            other => other,
        })
        .collect()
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
    // A number with no type is one more thing that Rattle won't guess.
    let suffixed = |text: &str| -> String {
        let mut edits: Vec<(Range<usize>, String)> = Vec::new();
        for (at, call) in text.match_indices(&format!("::{name}(")) {
            let start = at + call.len();
            let Some(end) = text[start..].find(')').map(|end| start + end) else {
                continue;
            };
            let inside = &text[start..end];
            if let Ok(literal) = inside.parse::<proc_macro2::Literal>() {
                let new = with_suffixes(proc_macro2::TokenTree::Literal(literal).into());
                edits.push((start..end, new.to_string()));
            }
        }
        replace(text, edits)
    };
    let old = format!("Self::{name}(");
    for above in traits.above {
        let mut undo = Undo::default();
        let body =
            source[traits.body.clone()].replace(&old, &format!("<Self as {above}>::{name}("));
        let body = suffixed(&body);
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

/// `f(text)` to `f(&text)`, for an `f` that takes `&T`. Then `T` is `&str`, which has a
/// size, and not `str`. A trait that has an impl for `&T` passes it on to `T`.
fn refer_once_more(cargo: &Cargo, path: &Path, place: Place) -> Result<Option<String>> {
    struct Arguments(Place, Option<Range<usize>>);
    impl Arguments {
        fn look<'a>(&mut self, arguments: impl Iterator<Item = &'a syn::Expr>) {
            for argument in arguments {
                let start = argument.span().start();
                if (start.line, start.column + 1) == self.0 {
                    self.1 = Some(argument.span().byte_range());
                }
            }
        }
    }
    impl<'ast> Visit<'ast> for Arguments {
        fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
            self.look(call.args.iter());
            visit::visit_expr_method_call(self, call);
        }
        fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
            self.look(call.args.iter());
            visit::visit_expr_call(self, call);
        }
        // Such as `tri!(map.serialize_entry(..))`.
        fn visit_macro(&mut self, invocation: &'ast syn::Macro) {
            if let Ok(inner) = invocation.parse_body::<syn::Expr>() {
                self.visit_expr(&inner);
            }
        }
    }
    let source = fs::read_to_string(path)?;
    let Ok(file) = syn::parse_file(&source) else {
        return Ok(None);
    };
    let mut arguments = Arguments(place, None);
    arguments.visit_file(&file);
    let Some(range) = arguments.1 else {
        return Ok(None);
    };
    let old = &source[range.clone()];
    let mut undo = Undo::default();
    undo.write(path, replace(&source, vec![(range, format!("&{old}"))]))?;
    if cargo.check().is_ok() {
        return Ok(Some(format!("passed `&{old}`, so that no type is `str`")));
    }
    undo.undo()?;
    Ok(None)
}

/// `&text` to `&*text`, where rustc goes from `&Arc<str>` to `&str` by itself.
fn deref_first(cargo: &Cargo, path: &Path, place: Place) -> Result<Option<String>> {
    struct References(Place, Option<Range<usize>>);
    impl<'ast> Visit<'ast> for References {
        fn visit_expr_reference(&mut self, reference: &'ast syn::ExprReference) {
            let start = reference.span().start();
            if (start.line, start.column + 1) == self.0 {
                self.1 = Some(reference.expr.span().byte_range());
            }
            visit::visit_expr_reference(self, reference);
        }
    }
    let source = fs::read_to_string(path)?;
    let Ok(file) = syn::parse_file(&source) else {
        return Ok(None);
    };
    let mut references = References(place, None);
    references.visit_file(&file);
    let Some(inner) = references.1 else {
        return Ok(None);
    };
    for stars in ["*", "**"] {
        let mut undo = Undo::default();
        let edit = (inner.start..inner.start, stars.to_owned());
        undo.write(path, replace(&source, vec![edit]))?;
        if cargo.check().is_ok() {
            return Ok(Some(format!("wrote the deref of an `Arc` as `&{stars}`")));
        }
        undo.undo()?;
    }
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

    fn visit_item_impl(&mut self, block: &'ast syn::ItemImpl) {
        // An impl of a trait goes as a whole. Without a method that it writes, the
        // trait's own would run in its place, and nobody would notice.
        if block.trait_.is_none() {
            visit::visit_item_impl(self, block);
        }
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

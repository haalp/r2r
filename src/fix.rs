//! Fixes blockers in a copy of a crate.
//!
//! Only edits that keep the meaning of ordinary Rust are made, so there is no
//! `cfg` for Rattle in the result. Cargo is the referee: an edit that breaks
//! `cargo check` is dropped, and the tests are compared before and after.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};
use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use walkdir::WalkDir;

use crate::finding::Severity;
use crate::manifest::Manifest;
use crate::rules::{block_uses, is_text_or_slice, self_associated_result, uses_of, FINAL_METHODS};
use crate::scan::{relative, scan_crate_with, source_files, Scan};

/// A file larger than this is not written out as an array.
const MAX_INCLUDED_BYTES: usize = 64 * 1024;

pub struct Options {
    pub path: PathBuf,
    pub out: PathBuf,
    pub features: Vec<String>,
    pub default_features: bool,
    pub test: bool,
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
    pub tests: Tests,
}

impl Report {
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
                Ok(())
            }
        };
        out
    }
}

pub fn fix(options: &Options) -> Result<Report> {
    let original = Manifest::load(&options.path)?;
    let before = scan_crate_with(&original, &options.features, options.default_features)?;

    let out = &options.out;
    if out.exists() && fs::read_dir(out)?.next().is_some() {
        bail!("{} is not empty. Choose a new folder.", out.display());
    }
    copy_crate(&options.path, out)?;
    let cargo = Cargo { dir: out, options };
    if let Err(error) = cargo.check() {
        bail!("the crate doesn't pass `cargo check` before any edit, so no fix can be judged:\n{error}");
    }
    let tests_before = if options.test {
        Some(cargo.test())
    } else {
        None
    };

    let moved_root = move_root(out, &original, &cargo)?;
    let manifest = Manifest::load(out)?;
    let scan = scan_crate_with(&manifest, &options.features, options.default_features)?;

    let mut planned: Vec<(PathBuf, String, Edit)> = Vec::new();
    for path in source_files(out) {
        let source = fs::read_to_string(&path)?;
        let name = relative(out, &path);
        for edit in edits(&source, path.parent().unwrap_or(out)) {
            // The scan knows which code Rattle erases, so it has the last word.
            let wanted = scan.findings.iter().any(|finding| {
                finding.severity == Severity::Blocker
                    && finding.rule == edit.rule
                    && finding.file == name
                    && finding.line == edit.line
            });
            if wanted {
                planned.push((path.clone(), name.clone(), edit));
            }
        }
    }

    let sources: BTreeMap<PathBuf, String> = planned
        .iter()
        .map(|(path, _, _)| Ok((path.clone(), fs::read_to_string(path)?)))
        .collect::<Result<_>>()?;
    let mut keep = vec![true; planned.len()];
    write_edits(&sources, &planned, &keep)?;
    if !planned.is_empty() && cargo.check().is_err() {
        // Something in there is wrong. Add the edits one at a time.
        keep.fill(false);
        for index in 0..planned.len() {
            keep[index] = true;
            write_edits(&sources, &planned, &keep)?;
            keep[index] = cargo.check().is_ok();
            if let (false, Some(other)) = (keep[index], planned[index].2.otherwise.take()) {
                planned[index].2.what.push_str(&format!(", as `{other}`"));
                planned[index].2.text = other;
                keep[index] = true;
                write_edits(&sources, &planned, &keep)?;
                keep[index] = cargo.check().is_ok();
            }
        }
        write_edits(&sources, &planned, &keep)?;
    }

    let tests = match tests_before {
        None => Tests::NotRun,
        Some(before) if !before.ok => Tests::FailedBefore,
        Some(before) => {
            let after = cargo.test();
            if after.ok && after.passed == before.passed {
                Tests::Same(before.passed)
            } else {
                Tests::Changed {
                    before: before.passed,
                    after: after.passed,
                    failed: after.failed,
                }
            }
        }
    };

    let manifest = Manifest::load(out)?;
    let after = scan_crate_with(&manifest, &options.features, options.default_features)?;
    let (mut kept, mut dropped) = (Vec::new(), Vec::new());
    for ((_, name, edit), keep) in planned.into_iter().zip(keep) {
        if keep {
            kept.push((name, edit));
        } else {
            dropped.push((name, edit));
        }
    }
    Ok(Report {
        out: out.clone(),
        before,
        after,
        kept,
        dropped,
        moved_root,
        tests,
    })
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
        fs::write(path, apply(source, &chosen))?;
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
    };
    fixer.visit_file(&file);
    fixer.edits
}

struct Fixer<'a> {
    source: &'a str,
    folder: &'a Path,
    edits: Vec<Edit>,
    /// For each enclosing block, the names that its `use`s bring in, with their full paths.
    local_uses: Vec<BTreeMap<String, String>>,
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
    if pointer.mutability.is_some() {
        return None;
    }
    let mut inner = &*cast.expr;
    if let syn::Expr::Cast(_) = inner {
        inner = slice_cast(inner)?.0;
    }
    Some((inner, pointer, &slice.elem))
}

impl<'ast> Visit<'ast> for Fixer<'_> {
    fn visit_item_impl(&mut self, block: &'ast syn::ItemImpl) {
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
            for item in &block.items {
                let syn::ImplItem::Fn(function) = item else {
                    continue;
                };
                let method = function.sig.ident.to_string();
                if finals.contains(&method.as_str()) {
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
        // `&*(slice as *const [A] as *const [B])`
        if let (None, syn::Expr::Unary(unary)) = (&reference.mutability, &*reference.expr) {
            if let (syn::UnOp::Deref(_), syn::Expr::Paren(paren)) = (&unary.op, &*unary.expr) {
                if let Some((slice, pointer, element)) = slice_cast(&paren.expr) {
                    // The slice is named twice in the result, so it has to be a plain name.
                    if matches!(slice, syn::Expr::Path(_)) {
                        let slice = self.text(slice);
                        let text = format!(
                            "core::slice::from_raw_parts({slice}.as_ptr().cast::<{}>(), {slice}.len())",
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
        let skipped =
            entry.depth() == 1 && ["target", ".git"].iter().any(|n| entry.file_name() == *n);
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

struct Cargo<'a> {
    dir: &'a Path,
    options: &'a Options,
}

impl Cargo<'_> {
    fn command(&self, verb: &str) -> Command {
        let mut command = Command::new("cargo");
        command.arg(verb).current_dir(self.dir);
        if !self.options.default_features {
            command.arg("--no-default-features");
        }
        if !self.options.features.is_empty() {
            command
                .arg("--features")
                .arg(self.options.features.join(","));
        }
        command
    }

    /// What Cargo printed, if the crate doesn't compile.
    fn check(&self) -> std::result::Result<(), String> {
        match self.command("check").arg("--quiet").output() {
            Ok(output) if output.status.success() => Ok(()),
            Ok(output) => Err(String::from_utf8_lossy(&output.stderr).into_owned()),
            Err(error) => Err(format!("can't run cargo: {error}")),
        }
    }

    fn test(&self) -> TestRun {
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
}

#[derive(Default)]
struct TestRun {
    ok: bool,
    passed: usize,
    failed: Vec<String>,
}

fn count_passed(text: &str) -> usize {
    text.lines()
        .filter_map(|line| line.strip_prefix("test result: ")?.split_once(". "))
        .filter_map(|(_, rest)| rest.split(' ').next()?.parse::<usize>().ok())
        .sum()
}

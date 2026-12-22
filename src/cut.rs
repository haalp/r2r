//! Takes out of a ported tree what Rattle refused.
//!
//! The scanner only knows the rules that someone wrote down. This asks the
//! compiler instead: for each error, the smallest thing around it goes, if
//! Cargo can build the whole tree without it. What is lost is listed.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use syn::spanned::Spanned;
use syn::visit::{self, Visit};

use crate::cargo::Cargo;
use crate::fix::{try_edits, Edit, Planned};

pub struct Report {
    pub removed: Vec<(String, String)>,
    pub kept: Vec<(String, String)>,
}

impl Report {
    pub fn human(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "removed {} thing(s) that Rattle refused; {} that Cargo needs stay",
            self.removed.len(),
            self.kept.len()
        );
        for (title, list) in [("REMOVED", &self.removed), ("needed ", &self.kept)] {
            for (file, what) in list {
                let _ = writeln!(out, "  {title} {file}  {what}");
            }
        }
        out
    }
}

/// Every place that Rattle's output names in an error, as a file and a line.
/// An error inside a macro counts where the macro is called.
pub fn places(log: &str) -> Vec<(String, usize)> {
    let place = |text: &str| -> Option<(String, usize)> {
        let mut parts = text.trim().rsplitn(3, ':');
        let (_, line, file) = (parts.next()?, parts.next()?, parts.next()?);
        Some((file.to_owned(), line.parse().ok()?))
    };
    let mut found = Vec::new();
    let mut in_error = false;
    for line in log.lines() {
        if line.starts_with("error: ") {
            // Open goals are for a proof, and not a refusal.
            in_error = !line.contains("goals that proofs/")
                && !line.contains("no rule proves")
                && !line.contains("this depends on itself, or on an item that has an error");
        } else if in_error {
            let place = match line.trim_start().strip_prefix("--> ") {
                Some(rest) => place(rest),
                None => line
                    .strip_prefix("note: in the macro call at ")
                    .and_then(place),
            };
            if let Some(place) = place {
                if !found.contains(&place) {
                    found.push(place);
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
    let mut by_file: BTreeMap<PathBuf, Vec<usize>> = BTreeMap::new();
    for (file, line) in places(&text) {
        let path = tree.join(&file);
        if path.is_file() && !file.starts_with("external/") {
            by_file.entry(path).or_default().push(line);
        }
    }

    let mut report = Report {
        removed: Vec::new(),
        kept: Vec::new(),
    };
    // First the smallest thing around each error, then the impl around that.
    for level in 0..2 {
        let mut planned: Vec<Planned> = Vec::new();
        for (path, lines) in &by_file {
            let source = fs::read_to_string(path)?;
            let Ok(file) = syn::parse_file(&source) else {
                continue;
            };
            let name = path.strip_prefix(&tree)?.display().to_string();
            for line in lines {
                let mut finder = Finder {
                    source: &source,
                    line: *line,
                    around: Vec::new(),
                };
                finder.visit_file(&file);
                let index = finder.around.len().checked_sub(level + 1);
                let Some((range, what)) = index.map(|i| finder.around[i].clone()) else {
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
                            line: *line,
                            // Blank lines keep the numbers of the other errors right.
                            text: "\n".repeat(source[range.clone()].matches('\n').count()),
                            range,
                            otherwise: None,
                            what,
                        },
                    ));
                }
            }
        }
        if planned.is_empty() {
            continue;
        }
        let (removed, needed) = try_edits(&cargo, planned)?;
        for (name, edit) in &removed {
            if let Some(lines) = by_file.get_mut(&tree.join(name)) {
                lines.retain(|line| *line != edit.line);
            }
        }
        let say = |(name, edit): (String, Edit)| (format!("{name}:{}", edit.line), edit.what);
        report.removed.extend(removed.into_iter().map(say));
        if level == 1 {
            report.kept.extend(needed.into_iter().map(say));
        }
    }
    Ok(report)
}

/// The things around a line that could go, from the outermost in.
struct Finder<'a> {
    source: &'a str,
    line: usize,
    around: Vec<(Range<usize>, String)>,
}

impl Finder<'_> {
    fn has(&self, node: &impl Spanned) -> bool {
        let span = node.span();
        (span.start().line..=span.end().line).contains(&self.line)
    }

    fn note(&mut self, node: &impl Spanned, what: String) {
        self.around.push((node.span().byte_range(), what));
    }
}

impl<'ast> Visit<'ast> for Finder<'_> {
    fn visit_item(&mut self, item: &'ast syn::Item) {
        if !self.has(item) {
            return;
        }
        match item {
            syn::Item::Impl(block) => {
                let target = &self.source[block.self_ty.span().byte_range()];
                let what = match &block.trait_ {
                    Some((_, path, _)) => {
                        format!(
                            "impl {} for {target}",
                            &self.source[path.span().byte_range()]
                        )
                    }
                    None => format!("impl {target}"),
                };
                self.note(item, what);
            }
            syn::Item::Fn(function) => self.note(item, format!("fn {}", function.sig.ident)),
            syn::Item::Const(constant) => self.note(item, format!("const {}", constant.ident)),
            syn::Item::Use(_) => self.note(item, self.source[item.span().byte_range()].to_owned()),
            syn::Item::Macro(call) if call.ident.is_none() => {
                let text = &self.source[item.span().byte_range()];
                let short: String = text.chars().take(60).filter(|c| *c != '\n').collect();
                self.note(item, short);
            }
            _ => {}
        }
        visit::visit_item(self, item);
    }

    fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
        if !self.has(item) {
            return;
        }
        if let syn::ImplItem::Fn(function) = item {
            self.note(item, format!("fn {}", function.sig.ident));
        }
    }

    fn visit_trait_item(&mut self, item: &'ast syn::TraitItem) {
        if !self.has(item) {
            return;
        }
        if let syn::TraitItem::Fn(function) = item {
            self.note(item, format!("fn {} of a trait", function.sig.ident));
        }
    }

    // What is inside a function goes with the function.
    fn visit_block(&mut self, _: &'ast syn::Block) {}
}

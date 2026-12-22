//! Writes out what procedural derives generate.
//!
//! A derive sees only the tokens of its type. So each type is put in a probe
//! binary of the same package, with nothing but its procedural derives, and
//! rustc is asked for the expansion. That works for any derive macro.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use proc_macro2::TokenStream;
use quote::ToTokens;
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::{Attribute, Meta, Token};

use crate::cargo::Cargo;
use crate::fix::Edit;
use crate::pin::replace;
use crate::rules::{eval_cfg, BUILTIN_ATTRIBUTES, BUILTIN_DERIVES};

const PROBE: &str = "r2r_probe";

/// A type with procedural derives.
struct Target {
    file: PathBuf,
    /// The line of its first procedural derive.
    line: usize,
    range: Range<usize>,
    name: String,
    derives: Vec<String>,
    /// The type as the probe has it.
    probe: String,
    /// The type as it stays in the source.
    rest: String,
}

/// One edit for each type whose derives could be written out.
pub fn expand(
    cargo: &Cargo,
    files: &[PathBuf],
    features: &BTreeSet<String>,
    wanted: impl Fn(&Path, usize) -> bool,
) -> Result<Vec<(PathBuf, Edit)>> {
    let mut targets = Vec::new();
    let mut root_uses = String::new();
    for path in files {
        let source = fs::read_to_string(path)?;
        let Ok(file) = syn::parse_file(&source) else {
            continue;
        };
        for item in &file.items {
            if let syn::Item::ExternCrate(item) = item {
                if item.attrs.iter().any(|a| a.path().is_ident("macro_use")) && item.ident != "std"
                {
                    root_uses.push_str(&format!("#[macro_use] extern crate {};\n", item.ident));
                }
            }
        }
        let mut finder = Finder {
            source: &source,
            path,
            features,
            uses: vec![Vec::new()],
            targets: Vec::new(),
        };
        finder.visit_file(&file);
        targets.extend(finder.targets);
    }
    targets.retain(|target| wanted(&target.file, target.line));
    if targets.is_empty() {
        return Ok(Vec::new());
    }

    let mut probe = format!("#![allow(warnings)]\n{root_uses}");
    for (index, target) in targets.iter().enumerate() {
        probe.push_str(&format!("mod r2r_{index} {{\n{}\n}}\n", target.probe));
    }
    probe.push_str("fn main() {}\n");
    let expanded = run_probe(cargo, &probe)?;
    let generated = generated_items(&expanded, &targets);

    Ok(targets
        .into_iter()
        .zip(generated)
        .filter_map(|(target, generated)| {
            let generated = generated?;
            Some((
                target.file,
                Edit {
                    rule: "S007",
                    line: target.line,
                    column: 0,
                    range: target.range,
                    text: format!("{}\n{generated}", target.rest),
                    otherwise: None,
                    what: format!(
                        "wrote out `{}` for `{}`",
                        target.derives.join("`, `"),
                        target.name
                    ),
                },
            ))
        })
        .collect())
}

fn run_probe(cargo: &Cargo, probe: &str) -> Result<String> {
    let folder = cargo.dir.join(".r2r");
    fs::create_dir_all(&folder)?;
    fs::write(folder.join("probe.rs"), probe)?;
    let manifest = cargo.edit_manifest(|document| {
        let mut bin = toml_edit::Table::new();
        bin.insert("name", toml_edit::value(PROBE));
        bin.insert("path", toml_edit::value(".r2r/probe.rs"));
        let bins = document
            .entry("bin")
            .or_insert(toml_edit::Item::ArrayOfTables(Default::default()));
        if let Some(bins) = bins.as_array_of_tables_mut() {
            bins.push(bin);
        }
    })?;
    // `-Zunpretty` needs an unstable compiler, or this for the probe alone.
    let output = cargo
        .command("rustc")
        .args(["--quiet", "--profile=check", "--bin", PROBE])
        .args(["--", "-Zunpretty=expanded"])
        .env("RUSTC_BOOTSTRAP", PROBE)
        .output();
    cargo.restore_manifest(&manifest)?;
    fs::remove_dir_all(&folder)?;
    // The types that the probe lacks are errors, but the expansion comes first.
    Ok(String::from_utf8_lossy(&output.context("can't run cargo")?.stdout).into_owned())
}

/// For each target, what its derives added, if anything.
fn generated_items(expanded: &str, targets: &[Target]) -> Vec<Option<String>> {
    let mut modules: BTreeMap<String, Vec<syn::Item>> = BTreeMap::new();
    if let Ok(file) = syn::parse_file(expanded) {
        for item in file.items {
            if let syn::Item::Mod(module) = item {
                if let Some((_, items)) = module.content {
                    modules.insert(module.ident.to_string(), items);
                }
            }
        }
    }
    targets
        .iter()
        .enumerate()
        .map(|(index, target)| {
            let mut text = String::new();
            for item in modules.get(&format!("r2r_{index}"))? {
                let own = match item {
                    syn::Item::Struct(item) => item.ident == target.name.as_str(),
                    syn::Item::Enum(item) => item.ident == target.name.as_str(),
                    syn::Item::Use(_) => true,
                    _ => false,
                };
                if !own {
                    text.push_str(&expanded[item.span().byte_range()]);
                    text.push('\n');
                }
            }
            (!text.trim().is_empty()).then(|| stable(&dedent(&text)))
        })
        .collect()
}

/// Expansions name some private functions of the library. These are the macros they came from.
fn stable(text: &str) -> String {
    text.replace(
        "::core::panicking::panic_fmt(format_args!(",
        "::core::panic!(\"{}\", (format_args!(",
    )
    .replace(
        "::core::panicking::panic(\"internal error: entered unreachable code\")",
        "::core::unreachable!()",
    )
    .replace("::core::panicking::panic(", "::core::panic!(")
}

fn dedent(text: &str) -> String {
    text.lines()
        .map(|line| line.strip_prefix("    ").unwrap_or(line))
        .collect::<Vec<_>>()
        .join("\n")
}

struct Finder<'a> {
    source: &'a str,
    path: &'a Path,
    features: &'a BTreeSet<String>,
    /// The `use` items of each enclosing module.
    uses: Vec<Vec<String>>,
    targets: Vec<Target>,
}

fn text_of(tokens: impl ToTokens) -> String {
    let stream: TokenStream = tokens.to_token_stream();
    stream.to_string()
}

/// An attribute with the parts that `keep` rejects taken out, or `None` if nothing is left.
fn filtered(
    meta: &Meta,
    features: &BTreeSet<String>,
    keep: &dyn Fn(&Meta) -> Option<String>,
) -> Option<String> {
    if let Meta::List(list) = meta {
        if list.path.is_ident("cfg_attr") {
            let parts = list
                .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
                .ok()?;
            let mut parts = parts.iter();
            let condition = parts.next()?;
            if eval_cfg(condition, features) == Some(false) {
                return Some(text_of(meta));
            }
            let kept: Vec<String> = parts.filter_map(|p| filtered(p, features, keep)).collect();
            return (!kept.is_empty())
                .then(|| format!("cfg_attr({}, {})", text_of(condition), kept.join(", ")));
        }
    }
    keep(meta)
}

/// `derive(..)` with only the derives that `keep` accepts. Other attributes as they are.
fn derives_if(meta: &Meta, keep: &dyn Fn(&str) -> bool) -> Option<String> {
    let Meta::List(list) = meta else {
        return Some(text_of(meta));
    };
    if !list.path.is_ident("derive") {
        return Some(text_of(meta));
    }
    let paths = list
        .parse_args_with(Punctuated::<syn::Path, Token![,]>::parse_terminated)
        .ok()?;
    let kept: Vec<String> = paths
        .iter()
        .filter(|path| keep(&path.segments.last().unwrap().ident.to_string()))
        .map(text_of)
        .collect();
    (!kept.is_empty()).then(|| format!("derive({})", kept.join(", ")))
}

fn is_builtin_derive(name: &str) -> bool {
    BUILTIN_DERIVES.contains(&name)
}

/// Whether an attribute could be a derive's helper: a single unknown word.
fn is_helper(meta: &Meta) -> bool {
    meta.path()
        .get_ident()
        .is_some_and(|ident| !BUILTIN_ATTRIBUTES.contains(&ident.to_string().as_str()))
}

struct AttributeFinder(Vec<Attribute>);

impl<'ast> Visit<'ast> for AttributeFinder {
    fn visit_attribute(&mut self, attribute: &'ast Attribute) {
        self.0.push(attribute.clone());
    }
}

impl Finder<'_> {
    fn consider(&mut self, item: &syn::Item, attributes: &[Attribute], name: String) {
        let mut derives = Vec::new();
        let mut line = 0;
        for attribute in attributes {
            let mut lists = Vec::new();
            collect_derives(&attribute.meta, self.features, &mut lists);
            for path in lists {
                let derive = path.segments.last().unwrap().ident.to_string();
                if !is_builtin_derive(&derive) {
                    if line == 0 {
                        line = path.span().start().line;
                    }
                    derives.push((derive, path.segments.len() == 1));
                }
            }
        }
        if derives.is_empty() {
            return;
        }

        let range = item.span().byte_range();
        let base = range.start;
        let source = &self.source[range.clone()];
        let mut all = AttributeFinder(Vec::new());
        all.visit_item(item);
        let (mut probe, mut rest) = (Vec::new(), Vec::new());
        for attribute in &all.0 {
            let place = attribute.span().byte_range();
            let place = place.start - base..place.end - base;
            let old = &source[place.clone()];
            let show =
                |new: Option<String>| new.map_or_else(String::new, |new| format!("#[{new}]"));
            if attribute.path().is_ident("derive") || attribute.path().is_ident("cfg_attr") {
                let procedural = filtered(&attribute.meta, self.features, &|meta| {
                    derives_if(meta, &|name| !is_builtin_derive(name))
                });
                probe.push((place.clone(), show(procedural)));
            }
            let builtin = filtered(&attribute.meta, self.features, &|meta| {
                if is_helper(meta) {
                    None
                } else {
                    derives_if(meta, &is_builtin_derive)
                }
            });
            // An attribute that stays as it was keeps its layout.
            if builtin.as_deref() != Some(&text_of(&attribute.meta)) {
                debug_assert!(old.starts_with('#'));
                rest.push((place, show(builtin)));
            }
        }

        let mut uses: Vec<String> = self.uses.last().cloned().unwrap_or_default();
        for (derive, bare) in &derives {
            let imported = uses
                .iter()
                .any(|item| item.contains(derive.as_str()) || item.contains('*'));
            if *bare && !imported {
                match derive.as_str() {
                    "Serialize" | "Deserialize" => uses.push(format!("use serde::{derive};")),
                    "Error" => uses.push("use thiserror::Error;".to_owned()),
                    _ => {}
                }
            }
        }
        self.targets.push(Target {
            file: self.path.to_owned(),
            line,
            name,
            derives: derives.into_iter().map(|(name, _)| name).collect(),
            probe: format!("{}\n{}", uses.join("\n"), replace(source, probe)),
            rest: replace(source, rest),
            range,
        });
    }
}

fn collect_derives(meta: &Meta, features: &BTreeSet<String>, out: &mut Vec<syn::Path>) {
    let Meta::List(list) = meta else {
        return;
    };
    if list.path.is_ident("derive") {
        if let Ok(paths) =
            list.parse_args_with(Punctuated::<syn::Path, Token![,]>::parse_terminated)
        {
            out.extend(paths);
        }
    } else if list.path.is_ident("cfg_attr") {
        if let Ok(parts) = list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated) {
            let mut parts = parts.iter();
            // Where the condition depends on the build, the derive can't be written out.
            if parts.next().and_then(|c| eval_cfg(c, features)) == Some(true) {
                for part in parts {
                    collect_derives(part, features, out);
                }
            }
        }
    }
}

impl<'ast> Visit<'ast> for Finder<'_> {
    fn visit_file(&mut self, file: &'ast syn::File) {
        self.uses = vec![self.uses_in(&file.items)];
        visit::visit_file(self, file);
    }

    fn visit_item_mod(&mut self, module: &'ast syn::ItemMod) {
        if let Some((_, items)) = &module.content {
            let uses = self.uses_in(items);
            self.uses.push(uses);
            visit::visit_item_mod(self, module);
            self.uses.pop();
        }
    }

    fn visit_item(&mut self, item: &'ast syn::Item) {
        match item {
            syn::Item::Struct(it) => self.consider(item, &it.attrs, it.ident.to_string()),
            syn::Item::Enum(it) => self.consider(item, &it.attrs, it.ident.to_string()),
            _ => {}
        }
        visit::visit_item(self, item);
    }
}

impl Finder<'_> {
    /// The imports that could bring in a derive: those from outside the crate.
    fn uses_in(&self, items: &[syn::Item]) -> Vec<String> {
        items
            .iter()
            .filter_map(|item| {
                let syn::Item::Use(item) = item else {
                    return None;
                };
                let first = match &item.tree {
                    syn::UseTree::Path(path) => path.ident.to_string(),
                    _ => return None,
                };
                let outside =
                    !["crate", "self", "super", "std", "core", "alloc"].contains(&first.as_str());
                // An attribute may be a `cfg`, so the item goes in with its attributes.
                outside.then(|| self.source[item.span().byte_range()].to_owned())
            })
            .collect()
    }
}

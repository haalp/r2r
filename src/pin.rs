//! Replaces a build script by what it said on this machine.
//!
//! Its `cfg`s become `all()`, its `env!` values become literals, and the code
//! that it wrote to `OUT_DIR` moves into `src/generated/`.

use std::collections::BTreeSet;
use std::fs;
use std::ops::Range;
use std::path::{Component, Path, PathBuf};

use anyhow::Result;
use proc_macro2::{Delimiter, TokenStream, TokenTree};

use crate::cargo::{Cargo, ScriptOutput, Undo};
use crate::scan::source_files;

/// What was done, or why nothing could be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pinned {
    NoScript,
    Done {
        cfgs: usize,
        env: usize,
        files: usize,
    },
    Kept(String),
}

pub fn pin(cargo: &Cargo, has_script: bool) -> Result<Pinned> {
    if !has_script {
        return Ok(Pinned::NoScript);
    }
    let Some(output) = cargo.script_output()? else {
        return Ok(Pinned::Kept("Cargo reported no output of it".to_owned()));
    };
    if !output.links.is_empty() {
        return Ok(Pinned::Kept(format!(
            "it links native code: {}",
            output.links.join(", ")
        )));
    }

    let mut undo = Undo::default();
    let mut count = (0, 0, 0);
    let mut generated = BTreeSet::new();
    for path in source_files(&cargo.dir) {
        let source = fs::read_to_string(&path)?;
        let Ok(tokens) = source.parse::<TokenStream>() else {
            continue;
        };
        let mut pinner = Pinner {
            output: &output,
            portable: false,
            up: up_to_src(&cargo.dir, &path),
            edits: Vec::new(),
            generated: &mut generated,
            count: &mut count,
        };
        pinner.walk(tokens);
        let edits = pinner.edits;
        if !edits.is_empty() {
            undo.write(&path, replace(&source, edits))?;
        }
    }
    count.2 = generated.len();
    for name in &generated {
        let Ok(contents) = fs::read(output.out_dir.join(name)) else {
            undo.undo()?;
            return Ok(Pinned::Kept(format!("it wrote no `{name}`")));
        };
        undo.write(&cargo.dir.join("src/generated").join(name), contents)?;
    }

    let mut script = PathBuf::from("build.rs");
    undo.remember(&cargo.dir.join("Cargo.toml"));
    cargo.edit_manifest(|document| {
        if let Some(package) = document["package"].as_table_like_mut() {
            if let Some(path) = package.get("build").and_then(|b| b.as_str()) {
                script = path.into();
            }
            package.insert("build", toml_edit::value(false));
            package.remove("links");
        }
        document.remove("build-dependencies");
    })?;
    let script = cargo.dir.join(script);
    if script.is_file() {
        undo.remove(&script)?;
    }
    if let Err(error) = cargo.check() {
        undo.undo()?;
        return Ok(Pinned::Kept(format!(
            "the crate doesn't compile without it: {}",
            error.lines().find(|l| l.starts_with("error")).unwrap_or("")
        )));
    }
    Ok(Pinned::Done {
        cfgs: count.0,
        env: count.1,
        files: count.2,
    })
}

/// `../` for each folder between a file and `src/`.
fn up_to_src(dir: &Path, file: &Path) -> String {
    let depth = file.strip_prefix(dir.join("src")).map_or(1, |inner| {
        inner
            .components()
            .filter(|c| matches!(c, Component::Normal(_)))
            .count()
    });
    "../".repeat(depth.saturating_sub(1))
}

pub fn replace(source: &str, mut edits: Vec<(Range<usize>, String)>) -> String {
    edits.sort_by_key(|(range, _)| (range.start, range.end));
    let mut out = String::with_capacity(source.len());
    let mut at = 0;
    for (range, text) in edits {
        if range.start < at {
            continue;
        }
        out.push_str(&source[at..range.start]);
        out.push_str(&text);
        at = range.end;
    }
    out.push_str(&source[at..]);
    out
}

/// Whether a condition asks for x86's own instructions.
fn is_x86_only(condition: &str) -> bool {
    condition.starts_with("target_feature=")
        || ["target_arch=\"x86_64\"", "target_arch=\"x86\""].contains(&condition)
}

/// Makes the crate choose its portable code: its `cfg`s see neither x86 nor
/// any target feature. Returns how many conditions changed.
pub fn go_portable(cargo: &Cargo, undo: &mut Undo) -> Result<usize> {
    let output = ScriptOutput::default();
    let mut count = (0, 0, 0);
    for path in source_files(&cargo.dir) {
        let source = fs::read_to_string(&path)?;
        let Ok(tokens) = source.parse::<TokenStream>() else {
            continue;
        };
        let mut pinner = Pinner {
            output: &output,
            portable: true,
            up: String::new(),
            edits: Vec::new(),
            generated: &mut BTreeSet::new(),
            count: &mut count,
        };
        pinner.walk(tokens);
        let edits = pinner.edits;
        if !edits.is_empty() {
            undo.write(&path, replace(&source, edits))?;
        }
    }
    Ok(count.0)
}

struct Pinner<'a> {
    output: &'a ScriptOutput,
    portable: bool,
    up: String,
    edits: Vec<(Range<usize>, String)>,
    generated: &'a mut BTreeSet<String>,
    count: &'a mut (usize, usize, usize),
}

fn is_punct(tree: Option<&TokenTree>, c: char) -> bool {
    matches!(tree, Some(TokenTree::Punct(p)) if p.as_char() == c)
}

fn string(tree: Option<&TokenTree>) -> Option<String> {
    let Some(TokenTree::Literal(literal)) = tree else {
        return None;
    };
    syn::parse_str::<syn::LitStr>(&literal.to_string())
        .ok()
        .map(|text| text.value())
}

impl Pinner<'_> {
    fn walk(&mut self, tokens: TokenStream) {
        let trees: Vec<TokenTree> = tokens.into_iter().collect();
        let mut index = 0;
        while index < trees.len() {
            if let TokenTree::Ident(ident) = &trees[index] {
                let name = ident.to_string();
                // A macro may take a condition as plain tokens, and put it in a `cfg` itself.
                if self.portable && is_punct(trees.get(index + 1), '=') {
                    if let Some(value) = string(trees.get(index + 2)) {
                        if is_x86_only(&format!("{name}=\"{value}\"")) {
                            let end = trees[index + 2].span().byte_range().end;
                            self.edits
                                .push((ident.span().byte_range().start..end, "any()".to_owned()));
                            self.count.0 += 1;
                            index += 3;
                            continue;
                        }
                    }
                }
                let bang = is_punct(trees.get(index + 1), '!');
                let group = match trees.get(index + 1 + usize::from(bang)) {
                    Some(TokenTree::Group(group)) if group.delimiter() != Delimiter::None => {
                        Some(group)
                    }
                    _ => None,
                };
                if let Some(group) = group {
                    let whole =
                        ident.span().byte_range().start..group.span_close().byte_range().end;
                    match (name.as_str(), bang) {
                        ("cfg", _) => self.predicate(group.stream(), false),
                        ("cfg_attr", false) => self.predicate(group.stream(), true),
                        ("env" | "option_env", true) => {
                            let key = string(group.stream().into_iter().next().as_ref());
                            let value = key.and_then(|key| {
                                self.output
                                    .env
                                    .iter()
                                    .find(|(k, _)| *k == key)
                                    .map(|(_, v)| v.clone())
                            });
                            if let Some(value) = value {
                                let literal = format!("{value:?}");
                                let text = if name == "env" {
                                    literal
                                } else {
                                    format!("Some({literal})")
                                };
                                self.edits.push((whole, text));
                                self.count.1 += 1;
                                index += 3;
                                continue;
                            }
                        }
                        ("include" | "include_str" | "include_bytes", true) => {
                            if let Some(file) = out_dir_file(group.stream()) {
                                let range = group.span_open().byte_range().end
                                    ..group.span_close().byte_range().start;
                                self.edits
                                    .push((range, format!("\"{}generated/{file}\"", self.up)));
                                self.generated.insert(file);
                                index += 3;
                                continue;
                            }
                        }
                        _ => {}
                    }
                }
            }
            if let TokenTree::Group(group) = &trees[index] {
                self.walk(group.stream());
            }
            index += 1;
        }
    }

    /// Writes `all()` for each condition that the script turned on.
    fn predicate(&mut self, tokens: TokenStream, first_only: bool) {
        let trees: Vec<TokenTree> = tokens.into_iter().collect();
        for (index, tree) in trees.iter().enumerate() {
            match tree {
                TokenTree::Punct(p) if p.as_char() == ',' && first_only => return,
                TokenTree::Group(group) => self.predicate(group.stream(), false),
                TokenTree::Ident(ident) => {
                    if matches!(trees.get(index + 1), Some(TokenTree::Group(_))) {
                        continue;
                    }
                    let mut end = ident.span().byte_range().end;
                    let mut name = ident.to_string();
                    if is_punct(trees.get(index + 1), '=') {
                        let Some(value) = string(trees.get(index + 2)) else {
                            continue;
                        };
                        end = trees[index + 2].span().byte_range().end;
                        name = format!("{name}=\"{value}\"");
                    }
                    let value = if self.output.cfgs.contains(&name) {
                        Some("all()")
                    } else if self.portable && is_x86_only(&name) {
                        Some("any()")
                    } else {
                        None
                    };
                    if let Some(value) = value {
                        self.edits
                            .push((ident.span().byte_range().start..end, value.to_owned()));
                        self.count.0 += 1;
                    }
                }
                _ => {}
            }
        }
    }
}

/// The file that `concat!(env!("OUT_DIR"), "/name.rs")` names.
fn out_dir_file(tokens: TokenStream) -> Option<String> {
    let trees: Vec<TokenTree> = tokens.into_iter().collect();
    let [TokenTree::Ident(concat), TokenTree::Punct(_), TokenTree::Group(group), ..] = &trees[..]
    else {
        return None;
    };
    if concat != "concat" {
        return None;
    }
    let inner: Vec<TokenTree> = group.stream().into_iter().collect();
    let [TokenTree::Ident(env), TokenTree::Punct(_), TokenTree::Group(key), rest @ ..] = &inner[..]
    else {
        return None;
    };
    if env != "env"
        || string(key.stream().into_iter().next().as_ref()).as_deref() != Some("OUT_DIR")
    {
        return None;
    }
    let mut name = String::new();
    for tree in rest {
        match tree {
            TokenTree::Punct(p) if p.as_char() == ',' => {}
            TokenTree::Literal(_) => name.push_str(&string(Some(tree))?),
            _ => return None,
        }
    }
    let name = name.trim_start_matches('/').to_owned();
    (!name.is_empty() && !name.contains("..")).then_some(name)
}

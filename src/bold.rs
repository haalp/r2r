//! Edits that take something away.
//!
//! Rattle has no equivalent for some code. `--bold` removes it from the copy,
//! and Cargo says whether anything in the crate, or in its tree, needed it:
//!
//! - an impl of a trait for `Path`, `OsStr`, `CStr` or a `dyn` is deleted;
//! - so is one of `PartialEq` or `PartialOrd` for or with `str` or a slice;
//! - `repr(packed)` is dropped, which only costs memory, unless it is `C` or has a number;
//! - `read_volatile(&x)` becomes `black_box(x)`, a weaker barrier to the optimizer. Think
//!   twice about it in code that has to take the same time for every secret;
//! - a union becomes a struct with an option for each field. Reading a field
//!   other than the one that was written then panics, so a union that is used
//!   to reinterpret bytes is left alone.

use std::collections::BTreeMap;
use std::fs;
use std::ops::Range;

use anyhow::Result;
use syn::spanned::Spanned;
use syn::visit::{self, Visit};

use crate::cargo::Cargo;
use crate::finding::Severity;
use crate::fix::{Edit, Planned};
use crate::pin::replace;
use crate::scan::{relative, source_files, Scan};

pub(crate) fn edits(cargo: &Cargo, scan: &Scan) -> Result<Vec<Planned>> {
    let mut planned = Vec::new();
    for path in source_files(&cargo.dir) {
        let addresses = addresses(&fs::read_to_string(&path)?);
        let name = relative(&cargo.dir, &path);
        let lines = |rules: &[&str]| -> Vec<usize> {
            scan.findings
                .iter()
                .filter(|f| {
                    f.severity == Severity::Blocker && f.file == name && rules.contains(&f.rule)
                })
                .map(|f| f.line)
                .collect()
        };
        let (impls, unions) = (lines(&["S016", "S019"]), lines(&["S002"]));
        let packed = lines(&["S003"]);
        let volatile = lines(&["S010"]);
        for edit in addresses {
            planned.push((path.clone(), relative(&cargo.dir, &path), edit));
        }
        if impls.is_empty() && unions.is_empty() && packed.is_empty() && volatile.is_empty() {
            continue;
        }
        let source = fs::read_to_string(&path)?;
        let Ok(file) = syn::parse_file(&source) else {
            continue;
        };
        let mut finder = Impls {
            source: &source,
            lines: &impls,
            packed: &packed,
            volatile: &volatile,
            edits: Vec::new(),
        };
        finder.visit_file(&file);
        for edit in finder.edits {
            planned.push((path.clone(), name.clone(), edit));
        }
        if !unions.is_empty() {
            if let Some(edit) = without_unions(&source, &file, unions[0]) {
                // It rewrites the whole file, so it can't go with the others.
                planned.retain(|(of, _, _)| *of != path);
                let source = &edit.text;
                let mut text = source.clone();
                if let Ok(file) = syn::parse_file(source) {
                    let mut finder = Impls {
                        source,
                        lines: &[],
                        packed: &[],
                        volatile: &[],
                        edits: Vec::new(),
                    };
                    finder.visit_file(&file);
                    text = replace(
                        source,
                        finder
                            .edits
                            .into_iter()
                            .map(|e| (e.range, e.text))
                            .collect(),
                    );
                }
                planned.push((path.clone(), name.clone(), Edit { text, ..edit }));
            }
        }
    }
    Ok(planned)
}

/// `let f = some_fn; f as usize`. Rust promises nothing about a function's
/// address, not even that it differs from another's, so any number will do.
fn addresses(source: &str) -> Vec<Edit> {
    struct Finder {
        functions: Vec<String>,
        held: Vec<String>,
        edits: Vec<Edit>,
    }
    impl<'ast> Visit<'ast> for Finder {
        fn visit_local(&mut self, local: &'ast syn::Local) {
            if let (syn::Pat::Ident(name), Some(init)) = (&local.pat, &local.init) {
                let is_function = match &*init.expr {
                    syn::Expr::Path(path) => path
                        .path
                        .get_ident()
                        .is_some_and(|i| self.functions.contains(&i.to_string())),
                    _ => false,
                };
                if is_function {
                    self.held.push(name.ident.to_string());
                }
            }
            visit::visit_local(self, local);
        }
        fn visit_expr_cast(&mut self, cast: &'ast syn::ExprCast) {
            let to_number = matches!(&*cast.ty, syn::Type::Path(ty) if ty.path.is_ident("usize"));
            let held = matches!(&*cast.expr, syn::Expr::Path(path)
                if path.path.get_ident().is_some_and(|i| self.held.contains(&i.to_string())));
            if to_number && held {
                self.edits.push(Edit {
                    rule: "S027",
                    line: cast.span().start().line,
                    column: 0,
                    range: cast.span().byte_range(),
                    text: "1usize".to_owned(),
                    otherwise: None,
                    what: "wrote a fixed number for the ADDRESS of a function".to_owned(),
                });
            }
            visit::visit_expr_cast(self, cast);
        }
    }
    struct Functions(Vec<String>);
    impl<'ast> Visit<'ast> for Functions {
        fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
            self.0.push(item.sig.ident.to_string());
            visit::visit_item_fn(self, item);
        }
    }
    let Ok(file) = syn::parse_file(source) else {
        return Vec::new();
    };
    let mut functions = Functions(Vec::new());
    functions.visit_file(&file);
    let mut finder = Finder {
        functions: functions.0,
        held: Vec::new(),
        edits: Vec::new(),
    };
    finder.visit_file(&file);
    finder.edits
}

struct Impls<'a> {
    source: &'a str,
    lines: &'a [usize],
    packed: &'a [usize],
    volatile: &'a [usize],
    edits: Vec<Edit>,
}

impl<'ast> Visit<'ast> for Impls<'_> {
    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        if let (syn::Expr::Path(path), Some(syn::Expr::Reference(value))) =
            (&*call.func, call.args.first())
        {
            let line = path.span().start().line;
            let is_read = path
                .path
                .segments
                .last()
                .is_some_and(|s| s.ident == "read_volatile");
            if is_read && self.volatile.contains(&line) {
                let value = &self.source[value.expr.span().byte_range()];
                self.edits.push(Edit {
                    rule: "S010",
                    line,
                    column: 0,
                    range: call.span().byte_range(),
                    text: format!("core::hint::black_box({value})"),
                    otherwise: None,
                    what: "wrote `read_volatile` as `black_box`, a WEAKER barrier".to_owned(),
                });
            }
        }
        visit::visit_expr_call(self, call);
    }

    fn visit_item_struct(&mut self, item: &'ast syn::ItemStruct) {
        for attribute in &item.attrs {
            let line = attribute.span().start().line;
            let plain = attribute.path().is_ident("repr")
                && attribute
                    .parse_args::<syn::Ident>()
                    .is_ok_and(|word| word == "packed");
            if plain && self.packed.contains(&line) {
                self.edits.push(Edit {
                    rule: "S003",
                    line,
                    column: 0,
                    range: attribute.span().byte_range(),
                    text: String::new(),
                    otherwise: None,
                    what: format!("dropped `repr(packed)` of `{}`", item.ident),
                });
            }
        }
    }

    fn visit_item_impl(&mut self, block: &'ast syn::ItemImpl) {
        let Some((_, path, _)) = &block.trait_ else {
            return visit::visit_item_impl(self, block);
        };
        // The findings are on the header, or on an associated type inside.
        let first = block.impl_token.span().start().line;
        let last = block.brace_token.span.close().end().line;
        if let Some(line) = self.lines.iter().find(|l| (first..=last).contains(l)) {
            let header = &self.source[path.span().byte_range()];
            let target = &self.source[block.self_ty.span().byte_range()];
            self.edits.push(Edit {
                rule: "S016",
                line: *line,
                column: 0,
                range: block.span().byte_range(),
                text: String::new(),
                otherwise: None,
                what: format!("REMOVED `impl {header} for {target}`"),
            });
        } else {
            visit::visit_item_impl(self, block);
        }
    }
}

fn is_plain(ty: &syn::Type) -> bool {
    match ty {
        syn::Type::Array(_) | syn::Type::Ptr(_) => true,
        syn::Type::Path(path) => path.path.get_ident().is_some_and(|ident| {
            [
                "u8", "u16", "u32", "u64", "u128", "usize", "i8", "i16", "i32", "i64", "i128",
                "isize", "f32", "f64", "bool", "char",
            ]
            .contains(&ident.to_string().as_str())
        }),
        _ => false,
    }
}

/// The file with each union as a struct of options, as one edit.
fn without_unions(source: &str, file: &syn::File, line: usize) -> Option<Edit> {
    struct Unions<'a> {
        source: &'a str,
        /// Union name to field names.
        found: BTreeMap<String, Vec<String>>,
        edits: Vec<(Range<usize>, String)>,
        punned: bool,
    }
    impl<'ast> Visit<'ast> for Unions<'_> {
        fn visit_item_union(&mut self, item: &'ast syn::ItemUnion) {
            if item.fields.named.iter().filter(|f| is_plain(&f.ty)).count() > 1 {
                self.punned = true;
                return;
            }
            let mut none = String::new();
            for field in &item.fields.named {
                let ty = field.ty.span().byte_range();
                self.edits
                    .push((ty.clone(), format!("Option<{}>", &self.source[ty])));
                for attribute in field.attrs.iter().filter(|a| a.path().is_ident("cfg")) {
                    none.push_str(&self.source[attribute.span().byte_range()]);
                    none.push(' ');
                }
                none.push_str(&format!("{}: None, ", field.ident.as_ref().unwrap()));
            }
            self.edits
                .push((item.union_token.span().byte_range(), "struct".to_owned()));
            for attribute in item.attrs.iter().filter(|a| a.path().is_ident("repr")) {
                self.edits
                    .push((attribute.span().byte_range(), String::new()));
            }
            let (generics, arguments, bounds) = item.generics.split_for_impl();
            let end = item.span().byte_range().end;
            use quote::ToTokens;
            self.edits.push((
                end..end,
                format!(
                    "\n\nimpl{} {}{} {} {{\n    const R2R_NONE: Self = Self {{ {none}}};\n}}",
                    generics.to_token_stream(),
                    item.ident,
                    arguments.to_token_stream(),
                    bounds.to_token_stream()
                ),
            ));
            self.found.insert(
                item.ident.to_string(),
                item.fields
                    .named
                    .iter()
                    .map(|f| f.ident.as_ref().unwrap().to_string())
                    .collect(),
            );
        }
    }
    struct Uses<'a> {
        source: &'a str,
        found: &'a BTreeMap<String, Vec<String>>,
        /// Fields and variables that hold a union.
        holders: Vec<String>,
        edits: Vec<(Range<usize>, String)>,
    }
    impl<'ast> Visit<'ast> for Uses<'_> {
        fn visit_expr_struct(&mut self, literal: &'ast syn::ExprStruct) {
            if let Some(ident) = literal.path.get_ident() {
                if self.found.contains_key(&ident.to_string()) {
                    if let Some(field) = literal.fields.first() {
                        let syn::Member::Named(name) = &field.member else {
                            return;
                        };
                        let value = &self.source[field.expr.span().byte_range()];
                        self.edits.push((
                            literal.span().byte_range(),
                            format!("{ident} {{ {name}: Some({value}), ..{ident}::R2R_NONE }}"),
                        ));
                        return;
                    }
                }
            }
            visit::visit_expr_struct(self, literal);
        }
        fn visit_expr_field(&mut self, field: &'ast syn::ExprField) {
            if let syn::Member::Named(name) = &field.member {
                let known = self.found.values().flatten().any(|f| name == f.as_str());
                let holder = match &*field.base {
                    syn::Expr::Field(base) => match &base.member {
                        syn::Member::Named(name) => name.to_string(),
                        syn::Member::Unnamed(index) => index.index.to_string(),
                    },
                    syn::Expr::Path(path) => path
                        .path
                        .get_ident()
                        .map(ToString::to_string)
                        .unwrap_or_default(),
                    _ => String::new(),
                };
                if known && self.holders.contains(&holder) {
                    let old = &self.source[field.span().byte_range()];
                    self.edits.push((
                        field.span().byte_range(),
                        format!("(*{old}.as_ref().unwrap())"),
                    ));
                    return;
                }
            }
            visit::visit_expr_field(self, field);
        }
    }
    struct Holders<'a>(&'a BTreeMap<String, Vec<String>>, Vec<String>);
    impl<'ast> Visit<'ast> for Holders<'_> {
        fn visit_field(&mut self, field: &'ast syn::Field) {
            if let (Some(name), syn::Type::Path(path)) = (&field.ident, &field.ty) {
                if path
                    .path
                    .segments
                    .last()
                    .is_some_and(|s| self.0.contains_key(&s.ident.to_string()))
                {
                    self.1.push(name.to_string());
                }
            }
        }
    }

    let mut unions = Unions {
        source,
        found: BTreeMap::new(),
        edits: Vec::new(),
        punned: false,
    };
    unions.visit_file(file);
    if unions.punned || unions.found.is_empty() {
        return None;
    }
    let mut holders = Holders(&unions.found, Vec::new());
    holders.visit_file(file);
    let mut uses = Uses {
        source,
        found: &unions.found,
        holders: holders.1,
        edits: Vec::new(),
    };
    uses.visit_file(file);
    let names: Vec<&str> = unions.found.keys().map(String::as_str).collect();
    let what = format!(
        "wrote `{}` as a struct with an option for each field",
        names.join("`, `")
    );
    let mut edits = unions.edits;
    edits.extend(uses.edits);
    Some(Edit {
        rule: "S002",
        line,
        column: 0,
        range: 0..source.len(),
        text: replace(source, edits),
        otherwise: None,
        what,
    })
}

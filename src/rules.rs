//! The source rules: what Rattle's Rust dialect refuses or reads differently.
//!
//! Each rule cites the part of Rattle's own documentation it comes from, as of
//! the initial release (anthropics/rattle 3237c14). `docs/RULES.md` lists them.

use std::collections::BTreeSet;

use proc_macro2::Span;
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::{Attribute, Expr, Lit, Meta, Token};

use crate::finding::{Finding, Severity};

/// Derives that the dialect provides itself.
const BUILTIN_DERIVES: &[&str] = &[
    "Clone",
    "Copy",
    "Debug",
    "Default",
    "PartialEq",
    "Eq",
    "PartialOrd",
    "Ord",
    "Hash",
];

/// Attributes that are part of the language, so never a macro.
const BUILTIN_ATTRIBUTES: &[&str] = &[
    "allow",
    "automatically_derived",
    "bench",
    "cfg",
    "cfg_attr",
    "cold",
    "crate_name",
    "crate_type",
    "default",
    "deny",
    "deprecated",
    "derive",
    "doc",
    "expect",
    "export_name",
    "feature",
    "forbid",
    "global_allocator",
    "ignore",
    "inline",
    "link",
    "link_name",
    "link_section",
    "macro_export",
    "macro_use",
    "must_use",
    "no_main",
    "no_mangle",
    "no_std",
    "non_exhaustive",
    "panic_handler",
    "path",
    "proc_macro",
    "proc_macro_attribute",
    "proc_macro_derive",
    "recursion_limit",
    "repr",
    "should_panic",
    "target_feature",
    "test",
    "track_caller",
    "type_length_limit",
    "used",
    "warn",
    "windows_subsystem",
];

/// Tool namespaces whose attributes the compiler ignores.
/// `formatter` is Rattle's own, for crates that are already partly ported.
const TOOL_NAMESPACES: &[&str] = &[
    "rustfmt",
    "clippy",
    "diagnostic",
    "rustdoc",
    "miri",
    "formatter",
];

/// Names that are ordinary in a `.rs` file but can't be spelled in a `.rt` file.
const RATTLE_WORDS: &[&str] = &["ghost", "requires", "ensures", "gen"];

/// Glob imports that bring unchecked library functions into scope.
const HAZARD_GLOBS: &[&str] = &[
    "std::vec",
    "alloc::vec",
    "core::slot",
    "core::slice",
    "std::alloc",
    "std::io",
    "std::os::linux",
];

/// Counts that the report prints beside the findings.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Stats {
    pub files: usize,
    pub lines: usize,
    pub functions: usize,
    pub unsafe_blocks: usize,
    pub tests: usize,
}

impl Stats {
    pub fn add(&mut self, other: &Stats) {
        self.files += other.files;
        self.lines += other.lines;
        self.functions += other.functions;
        self.unsafe_blocks += other.unsafe_blocks;
        self.tests += other.tests;
    }
}

/// What one file contributes. `pending` holds uses of attributes and derives
/// that are macros: they are findings only if no `macro_rules!` of that name
/// exists anywhere in the crate, which one file can't know.
#[derive(Debug, Default)]
pub struct FileScan {
    pub findings: Vec<Finding>,
    pub pending: Vec<(String, Finding)>,
    pub declared_macros: Vec<String>,
    pub needs_const_eval: bool,
    pub stats: Stats,
}

pub fn scan_file(relative: &str, source: &str) -> FileScan {
    let mut scan = FileScan::default();
    scan.stats.files = 1;
    scan.stats.lines = source.lines().count();

    let file = match syn::parse_file(source) {
        Ok(file) => file,
        Err(error) => {
            scan.findings.push(Finding::new(
                "S000",
                Severity::Review,
                relative,
                error.span().start().line,
                format!("could not parse this file as Rust, so it was not checked: {error}"),
            ));
            return scan;
        }
    };

    let mut visitor = Visitor {
        file: relative,
        scan,
        seen_words: BTreeSet::new(),
        cfg_depth: 0,
    };
    visitor.visit_file(&file);
    visitor.scan
}

struct Visitor<'a> {
    file: &'a str,
    scan: FileScan,
    seen_words: BTreeSet<&'static str>,
    /// How many enclosing items carry a `cfg`.
    cfg_depth: usize,
}

impl Visitor<'_> {
    fn push(
        &mut self,
        rule: &'static str,
        severity: Severity,
        span: Span,
        message: impl Into<String>,
    ) {
        self.scan.findings.push(Finding::new(
            rule,
            severity,
            self.file,
            span.start().line,
            message,
        ));
    }

    /// A macro that the crate may define itself. Under a `cfg`, Rattle erases
    /// the item when the condition is false, so there it is only a review.
    fn pend(
        &mut self,
        name: String,
        rule: &'static str,
        span: Span,
        mut message: String,
        conditional: bool,
    ) {
        let severity = if conditional {
            message.push_str(" It is under a `cfg`, so this matters only when that holds.");
            Severity::Review
        } else {
            Severity::Blocker
        };
        let finding = Finding::new(rule, severity, self.file, span.start().line, message);
        self.scan.pending.push((name, finding));
    }

    fn check_derive(&mut self, path: &syn::Path, conditional: bool) {
        let Some(last) = path.segments.last() else {
            return;
        };
        let name = last.ident.to_string();
        if BUILTIN_DERIVES.contains(&name.as_str()) {
            return;
        }
        self.pend(
            name.clone(),
            "S007",
            path.span(),
            format!("`#[derive({name})]` is a procedural macro. Rattle has none, so write the impl by hand or as a `macro_rules!` derive."),
            conditional,
        );
    }

    fn check_derive_list(&mut self, attribute: &Attribute, conditional: bool) {
        let mut paths = Vec::new();
        let _ = attribute.parse_nested_meta(|meta| {
            paths.push(meta.path.clone());
            Ok(())
        });
        for path in &paths {
            self.check_derive(path, conditional);
        }
    }

    fn check_repr(&mut self, attribute: &Attribute, on_enum: bool) {
        let mut words = Vec::new();
        let _ = attribute.parse_nested_meta(|meta| {
            if let Some(ident) = meta.path.get_ident() {
                words.push(ident.to_string());
            }
            // `packed(2)` and `align(8)` carry an argument that has to be consumed.
            if meta.input.peek(syn::token::Paren) {
                let _: proc_macro2::TokenStream =
                    meta.input.parse::<proc_macro2::Group>()?.stream();
            }
            Ok(())
        });
        for word in words {
            match word.as_str() {
                "packed" => self.push(
                    "S003",
                    Severity::Blocker,
                    attribute.span(),
                    "`repr(packed)` is not supported.",
                ),
                "C" | "u128" | "i128" if on_enum => self.push(
                    "S003",
                    Severity::Blocker,
                    attribute.span(),
                    format!("`repr({word})` on an enum is not supported."),
                ),
                _ => {}
            }
        }
    }

    /// Notes each condition that Rattle's single target decides in advance.
    fn check_cfg(&mut self, meta: &Meta) {
        match meta {
            Meta::Path(path) => {
                if path.is_ident("windows") {
                    self.push(
                        "S030",
                        Severity::Info,
                        path.span(),
                        "`cfg(windows)` never holds: Rattle's only target is x86-64 Linux, so this code is erased before it is checked.",
                    );
                }
            }
            Meta::NameValue(pair) => {
                let Some(key) = pair.path.get_ident().map(ToString::to_string) else {
                    return;
                };
                let value = match &pair.value {
                    Expr::Lit(literal) => match &literal.lit {
                        Lit::Str(text) => text.value(),
                        _ => return,
                    },
                    _ => return,
                };
                let fixed = match key.as_str() {
                    "target_os" => Some("linux"),
                    "target_arch" => Some("x86_64"),
                    "target_family" => Some("unix"),
                    "target_pointer_width" => Some("64"),
                    "target_endian" => Some("little"),
                    _ => None,
                };
                if key == "target_feature" {
                    self.push(
                        "S031",
                        Severity::Review,
                        pair.span(),
                        format!("`target_feature = \"{value}\"` never holds in Rattle, so the code under it is erased and the fallback runs."),
                    );
                } else if let Some(fixed) = fixed {
                    if value != fixed {
                        self.push(
                            "S030",
                            Severity::Info,
                            pair.span(),
                            format!("`{key} = \"{value}\"` never holds: Rattle's only target is x86-64 Linux, so this code is erased before it is checked."),
                        );
                    }
                }
            }
            Meta::List(list) => {
                if let Ok(inner) =
                    list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
                {
                    for meta in &inner {
                        self.check_cfg(meta);
                    }
                }
            }
        }
    }

    fn check_attribute(&mut self, attribute: &Attribute, on_enum: bool, conditional: bool) {
        let path = attribute.path();
        let Some(first) = path.segments.first().map(|s| s.ident.to_string()) else {
            return;
        };

        if path.segments.len() > 1 {
            if !TOOL_NAMESPACES.contains(&first.as_str()) {
                let name = path
                    .segments
                    .last()
                    .map(|s| s.ident.to_string())
                    .unwrap_or_default();
                let shown = path_text(path);
                self.pend(
                    name,
                    "S008",
                    path.span(),
                    format!("`#[{shown}]` is a procedural attribute macro. Rattle has none."),
                    conditional,
                );
            }
            return;
        }

        match first.as_str() {
            "derive" => self.check_derive_list(attribute, conditional),
            "repr" => self.check_repr(attribute, on_enum),
            "cfg" => {
                if let Ok(meta) = attribute.parse_args::<Meta>() {
                    self.check_cfg(&meta);
                }
            }
            "cfg_attr" => {
                let Ok(parts) =
                    attribute.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
                else {
                    return;
                };
                let mut parts = parts.iter();
                if let Some(condition) = parts.next() {
                    self.check_cfg(condition);
                }
                for applied in parts {
                    if let Meta::List(list) = applied {
                        if list.path.is_ident("derive") {
                            if let Ok(derives) = list
                                .parse_args_with(Punctuated::<syn::Path, Token![,]>::parse_terminated)
                            {
                                // A derive inside a cfg_attr is conditional by construction.
                                for derive in &derives {
                                    self.check_derive(derive, true);
                                }
                            }
                        }
                    }
                }
            }
            "link" => self.push(
                "S009",
                Severity::Blocker,
                attribute.span(),
                "`#[link]` is refused. Foreign code is linked through the rule's `cc_deps`.",
            ),
            "global_allocator" => self.push(
                "S010",
                Severity::Blocker,
                attribute.span(),
                "`#[global_allocator]` and `GlobalAlloc` are refused.",
            ),
            "proc_macro" | "proc_macro_derive" | "proc_macro_attribute" => self.push(
                "S007",
                Severity::Blocker,
                attribute.span(),
                "this defines a procedural macro. Rattle has none.",
            ),
            "feature" => self.push(
                "S032",
                Severity::Review,
                attribute.span(),
                "`#![feature(..)]` asks for nightly Rust. Rattle follows stable Rust's dialect, so each feature needs checking by hand.",
            ),
            "target_feature" => self.push(
                "S031",
                Severity::Review,
                attribute.span(),
                "`#[target_feature]` has no meaning in Rattle. SIMD goes through `Simd<T, N>`.",
            ),
            "no_mangle" | "export_name" => self.push(
                "S013",
                Severity::Review,
                attribute.span(),
                "this exports a symbol to foreign code. A crate that foreign code calls needs `proved = False`.",
            ),
            name if BUILTIN_ATTRIBUTES.contains(&name) => {}
            name => {
                let name = name.to_owned();
                let message =
                    format!("`#[{name}]` is a procedural attribute macro. Rattle has none.");
                self.pend(name, "S008", path.span(), message, conditional);
            }
        }
    }

    fn check_attributes(&mut self, attributes: &[Attribute], on_enum: bool) {
        let conditional = self.cfg_depth > 0 || has_cfg(attributes);
        for attribute in attributes {
            self.check_attribute(attribute, on_enum, conditional);
        }
    }

    fn check_path_text(&mut self, text: &str, span: Span) {
        if text.starts_with("core::arch") || text.starts_with("std::arch") {
            self.push(
                "S005",
                Severity::Blocker,
                span,
                "`core::arch` is not available. SIMD goes through `Simd<T, N>`.",
            );
        } else if text.starts_with("std::process::Command")
            || text.starts_with("std::process::Child")
            || text.starts_with("std::process::Stdio")
        {
            self.push(
                "S011",
                Severity::Blocker,
                span,
                "Rattle's library can't start a process.",
            );
        } else if text.ends_with("GlobalAlloc") {
            self.push(
                "S010",
                Severity::Blocker,
                span,
                "`#[global_allocator]` and `GlobalAlloc` are refused.",
            );
        } else if text.ends_with("read_volatile") {
            self.push(
                "S010",
                Severity::Blocker,
                span,
                "`read_volatile` is refused.",
            );
        }
    }

    fn walk_use(&mut self, prefix: &str, tree: &syn::UseTree) {
        match tree {
            syn::UseTree::Path(path) => {
                let next = join(prefix, &path.ident.to_string());
                self.walk_use(&next, &path.tree);
            }
            syn::UseTree::Name(name) => {
                let full = join(prefix, &name.ident.to_string());
                self.check_path_text(&full, name.span());
            }
            syn::UseTree::Rename(rename) => {
                let full = join(prefix, &rename.ident.to_string());
                self.check_path_text(&full, rename.span());
            }
            syn::UseTree::Glob(glob) => {
                self.check_path_text(prefix, glob.span());
                if prefix == "std::process" {
                    self.push(
                        "S011",
                        Severity::Blocker,
                        glob.span(),
                        "Rattle's library can't start a process.",
                    );
                }
                if HAZARD_GLOBS.contains(&prefix) {
                    self.push(
                        "S033",
                        Severity::Review,
                        glob.span(),
                        format!("`use {prefix}::*` brings Rattle's unchecked library functions into scope, where they can hide your own of the same name. Import by name."),
                    );
                }
            }
            syn::UseTree::Group(group) => {
                for item in &group.items {
                    self.walk_use(prefix, item);
                }
            }
        }
    }
}

fn has_cfg(attributes: &[Attribute]) -> bool {
    attributes.iter().any(|a| a.path().is_ident("cfg"))
}

fn join(prefix: &str, segment: &str) -> String {
    if prefix.is_empty() {
        segment.to_owned()
    } else {
        format!("{prefix}::{segment}")
    }
}

fn path_text(path: &syn::Path) -> String {
    let mut text = String::new();
    for (index, segment) in path.segments.iter().enumerate() {
        if index > 0 {
            text.push_str("::");
        }
        text.push_str(&segment.ident.to_string());
    }
    text
}

impl<'ast> Visit<'ast> for Visitor<'_> {
    fn visit_file(&mut self, file: &'ast syn::File) {
        self.check_attributes(&file.attrs, false);
        let conditional = has_cfg(&file.attrs);
        self.cfg_depth += usize::from(conditional);
        for item in &file.items {
            self.visit_item(item);
        }
        self.cfg_depth -= usize::from(conditional);
    }

    fn visit_item(&mut self, item: &'ast syn::Item) {
        let on_enum = matches!(item, syn::Item::Enum(_));
        let attributes: &[Attribute] = match item {
            syn::Item::Const(i) => &i.attrs,
            syn::Item::Enum(i) => &i.attrs,
            syn::Item::ExternCrate(i) => &i.attrs,
            syn::Item::Fn(i) => &i.attrs,
            syn::Item::ForeignMod(i) => &i.attrs,
            syn::Item::Impl(i) => &i.attrs,
            syn::Item::Macro(i) => &i.attrs,
            syn::Item::Mod(i) => &i.attrs,
            syn::Item::Static(i) => &i.attrs,
            syn::Item::Struct(i) => &i.attrs,
            syn::Item::Trait(i) => &i.attrs,
            syn::Item::TraitAlias(i) => &i.attrs,
            syn::Item::Type(i) => &i.attrs,
            syn::Item::Union(i) => &i.attrs,
            syn::Item::Use(i) => &i.attrs,
            _ => &[],
        };
        self.check_attributes(attributes, on_enum);
        // What is inside an item under a `cfg` is under it too.
        let conditional = has_cfg(attributes);
        self.cfg_depth += usize::from(conditional);
        visit::visit_item(self, item);
        self.cfg_depth -= usize::from(conditional);
    }

    // Attributes are handled where their item is known, so that `repr` can tell
    // an enum from a struct. Those on fields, variants, methods and statements
    // are reached here instead.
    fn visit_field(&mut self, field: &'ast syn::Field) {
        self.check_attributes(&field.attrs, false);
        visit::visit_field(self, field);
    }

    fn visit_variant(&mut self, variant: &'ast syn::Variant) {
        self.check_attributes(&variant.attrs, false);
        visit::visit_variant(self, variant);
    }

    fn visit_impl_item_fn(&mut self, function: &'ast syn::ImplItemFn) {
        self.check_attributes(&function.attrs, false);
        self.scan.stats.functions += 1;
        if function.attrs.iter().any(|a| a.path().is_ident("test")) {
            self.scan.stats.tests += 1;
        }
        visit::visit_impl_item_fn(self, function);
    }

    fn visit_trait_item_fn(&mut self, function: &'ast syn::TraitItemFn) {
        self.check_attributes(&function.attrs, false);
        self.scan.stats.functions += 1;
        visit::visit_trait_item_fn(self, function);
    }

    fn visit_attribute(&mut self, _: &'ast Attribute) {}

    fn visit_item_fn(&mut self, function: &'ast syn::ItemFn) {
        self.scan.stats.functions += 1;
        if function.attrs.iter().any(|a| a.path().is_ident("test")) {
            self.scan.stats.tests += 1;
        }
        visit::visit_item_fn(self, function);
    }

    fn visit_item_static(&mut self, item: &'ast syn::ItemStatic) {
        if matches!(item.mutability, syn::StaticMutability::Mut(_)) {
            self.push(
                "S001",
                Severity::Blocker,
                item.span(),
                format!("`static mut {}` is not supported. Use an atomic, a `Mutex` or a `Cell` in a `thread_local!`.", item.ident),
            );
        }
        visit::visit_item_static(self, item);
    }

    fn visit_item_union(&mut self, item: &'ast syn::ItemUnion) {
        self.push(
            "S002",
            Severity::Blocker,
            item.span(),
            format!("`union {}` is not supported.", item.ident),
        );
        visit::visit_item_union(self, item);
    }

    fn visit_item_foreign_mod(&mut self, block: &'ast syn::ItemForeignMod) {
        let has_static = block
            .items
            .iter()
            .any(|item| matches!(item, syn::ForeignItem::Static(_)));
        if has_static {
            self.push(
                "S009",
                Severity::Blocker,
                block.span(),
                "a static in an `extern` block is refused.",
            );
        }
        self.push(
            "S013",
            Severity::Review,
            block.span(),
            "this calls foreign code. Rattle takes each foreign function's contract as an axiom, and no theorem covers the executable.",
        );
        visit::visit_item_foreign_mod(self, block);
    }

    fn visit_abi(&mut self, abi: &'ast syn::Abi) {
        if abi
            .name
            .as_ref()
            .is_some_and(|name| name.value() == "system")
        {
            self.push(
                "S009",
                Severity::Blocker,
                abi.span(),
                "`extern \"system\"` is refused. Use `extern \"C\"`.",
            );
        }
        visit::visit_abi(self, abi);
    }

    fn visit_item_impl(&mut self, block: &'ast syn::ItemImpl) {
        if let Some((_, path, _)) = &block.trait_ {
            let name = path.segments.last().map(|s| s.ident.to_string());
            if name.as_deref() == Some("Clone") {
                for item in &block.items {
                    if let syn::ImplItem::Fn(function) = item {
                        if function.sig.ident == "clone_from" {
                            self.push(
                                "S014",
                                Severity::Blocker,
                                function.sig.span(),
                                "a written `clone_from` is refused, since it overrides a `final` method. Move its body into a function of its own.",
                            );
                        }
                    }
                }
            }
        }
        visit::visit_item_impl(self, block);
    }

    fn visit_item_use(&mut self, item: &'ast syn::ItemUse) {
        self.walk_use("", &item.tree);
        // The tree's identifiers are still walked, for the reserved words.
        visit::visit_item_use(self, item);
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        let text = path_text(path);
        self.check_path_text(&text, path.span());
        visit::visit_path(self, path);
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        if call.method == "read_volatile" {
            self.push(
                "S010",
                Severity::Blocker,
                call.method.span(),
                "`read_volatile` is refused.",
            );
        }
        visit::visit_expr_method_call(self, call);
    }

    fn visit_expr_unsafe(&mut self, block: &'ast syn::ExprUnsafe) {
        self.scan.stats.unsafe_blocks += 1;
        visit::visit_expr_unsafe(self, block);
    }

    fn visit_item_macro(&mut self, item: &'ast syn::ItemMacro) {
        if item.mac.path.is_ident("macro_rules") {
            if let Some(name) = &item.ident {
                self.scan.declared_macros.push(name.to_string());
            }
        }
        visit::visit_item_macro(self, item);
    }

    fn visit_macro(&mut self, invocation: &'ast syn::Macro) {
        let name = invocation
            .path
            .segments
            .last()
            .map(|s| s.ident.to_string())
            .unwrap_or_default();
        match name.as_str() {
            "asm" | "global_asm" | "naked_asm" => self.push(
                "S004",
                Severity::Blocker,
                invocation.span(),
                format!("`{name}!` is not supported. Rattle has its own `asm fn`, whose machine code is verified against a contract."),
            ),
            "include_bytes" => self.push(
                "S006",
                Severity::Blocker,
                invocation.span(),
                "`include_bytes!` is not supported. Check the bytes in as a constant array.",
            ),
            "thread_local" => self.scan.needs_const_eval = true,
            _ => {}
        }
        visit::visit_macro(self, invocation);
    }

    fn visit_ident(&mut self, ident: &'ast proc_macro2::Ident) {
        let text = ident.to_string();
        let text = text.strip_prefix("r#").unwrap_or(&text);
        if let Some(word) = RATTLE_WORDS.iter().find(|word| **word == text) {
            if self.seen_words.insert(word) {
                self.push(
                    "S040",
                    Severity::Info,
                    ident.span(),
                    format!("`{word}` is an ordinary name here, but a `.rt` file can't spell it. Rename it before lifting this file to `.rt`."),
                );
            }
        }
    }
}

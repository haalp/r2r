//! The source rules: what Rattle's Rust dialect refuses or reads differently.
//!
//! Each rule cites the part of Rattle's own documentation it comes from, as of
//! the initial release (anthropics/rattle 3237c14). `docs/RULES.md` lists them.

use std::collections::{BTreeMap, BTreeSet};

use proc_macro2::Span;
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::{Attribute, Expr, Lit, Meta, Token};

use crate::finding::{Finding, Severity};

/// Derives that the dialect provides itself.
pub(crate) const BUILTIN_DERIVES: &[&str] = &[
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
pub(crate) const BUILTIN_ATTRIBUTES: &[&str] = &[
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
pub(crate) const TOOL_NAMESPACES: &[&str] = &[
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

/// Library types with no size, which Rattle accepts only behind `&`, `Box` and the like.
const UNSIZED_NAMES: &[&str] = &["str", "OsStr", "Path", "CStr"];

/// Provided methods that Rattle's library marks `final`, by trait. An impl that
/// writes one is refused. Read from `rattle/library` at 3237c14.
pub(crate) const FINAL_METHODS: &[(&str, &[&str])] = &[
    ("Clone", &["clone_from"]),
    ("PartialEq", &["ne"]),
    ("PartialOrd", &["lt", "le", "gt", "ge"]),
    ("Ord", &["max", "min", "clamp"]),
    (
        "Iterator",
        &[
            "all",
            "any",
            "by_ref",
            "chain",
            "cloned",
            "cmp",
            "collect",
            "copied",
            "cycle",
            "enumerate",
            "eq",
            "filter",
            "filter_map",
            "find",
            "find_map",
            "flat_map",
            "flatten",
            "fold",
            "for_each",
            "fuse",
            "ge",
            "gt",
            "inspect",
            "is_sorted",
            "is_sorted_by",
            "is_sorted_by_key",
            "le",
            "lt",
            "map",
            "map_while",
            "max",
            "max_by",
            "max_by_key",
            "min",
            "min_by",
            "min_by_key",
            "ne",
            "partial_cmp",
            "partition",
            "peekable",
            "position",
            "product",
            "reduce",
            "rev",
            "rposition",
            "scan",
            "skip",
            "skip_while",
            "step_by",
            "sum",
            "take",
            "take_while",
            "try_fold",
            "try_for_each",
            "unzip",
            "zip",
        ],
    ),
    ("DoubleEndedIterator", &["rfind", "rfold", "try_rfold"]),
    ("BuildHasher", &["hash_one"]),
    ("RangeBounds", &["contains"]),
    ("ToOwned", &["clone_into"]),
    ("Write", &["by_ref", "write_fmt"]),
    ("Read", &["by_ref", "bytes", "chain", "take"]),
    ("BufRead", &["lines", "split"]),
];

/// Library types that have no size and, unlike `str` and slices, can't even
/// be named as an associated type.
const OPAQUE_UNSIZED: &[&str] = &["OsStr", "Path", "CStr"];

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
    /// Names of `macro_rules!`, and of traits as `trait Name`.
    pub declared_macros: Vec<String>,
    /// Modules declared as `#[cfg(..)] mod name;`, with whether the `cfg` is
    /// known to be false. Their files are erased or conditional with them.
    pub cfg_modules: Vec<(String, bool)>,
    /// Modules declared under no condition, or under one that is known to hold.
    pub open_modules: Vec<String>,
    /// Those of them that are for tests alone.
    pub test_modules: Vec<String>,
    pub needs_const_eval: bool,
    pub stats: Stats,
}

/// Scans a file with no feature turned on.
pub fn scan_file(relative: &str, source: &str) -> FileScan {
    scan_file_with(relative, source, &BTreeSet::new())
}

/// Scans a file, given the crate's features that are on.
pub fn scan_file_with(relative: &str, source: &str, features: &BTreeSet<String>) -> FileScan {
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
        features,
        file: relative,
        scan,
        seen_words: BTreeSet::new(),
        cfg_depth: 0,
        test_depth: 0,
        first_unsafe: 0,
        local_uses: Vec::new(),
        seen_random_state: false,
        generic_impl: false,
        type_parameters: Vec::new(),
    };
    visitor.visit_file(&file);
    let mut scan = visitor.scan;
    if scan.stats.unsafe_blocks > 0 {
        scan.findings.push(Finding::new(
            "S034",
            Severity::Review,
            relative,
            visitor.first_unsafe,
            format!(
                "{} unsafe block(s) in this file. Rattle verifies unsafe code too, and what it can't prove by itself, such as following a raw pointer, needs a handwritten proof in `proofs/`.",
                scan.stats.unsafe_blocks
            ),
        ));
    }
    scan
}

/// Whether a type has no size of its own: a slice, a `dyn`, or `str` and its kin.
fn parameters_of(generics: &syn::Generics) -> Vec<String> {
    generics
        .type_params()
        .map(|p| p.ident.to_string())
        .collect()
}

fn is_unsized(ty: &syn::Type) -> bool {
    match ty {
        syn::Type::Slice(_) | syn::Type::TraitObject(_) => true,
        syn::Type::Paren(inner) => is_unsized(&inner.elem),
        syn::Type::Group(inner) => is_unsized(&inner.elem),
        syn::Type::Path(path) => {
            path.qself.is_none()
                && path.path.segments.last().is_some_and(|s| {
                    s.arguments.is_empty() && UNSIZED_NAMES.contains(&s.ident.to_string().as_str())
                })
        }
        _ => false,
    }
}

/// Whether a type is `str` or a slice, the two unsized types that Rattle lets an impl be for.
pub(crate) fn is_text_or_slice(ty: &syn::Type) -> bool {
    match ty {
        syn::Type::Slice(_) => true,
        syn::Type::Path(path) => path.qself.is_none() && path.path.is_ident("str"),
        _ => false,
    }
}

/// The result type, if it is `Self::Name`.
pub(crate) fn self_associated_result(signature: &syn::Signature) -> Option<&syn::Type> {
    let syn::ReturnType::Type(_, ty) = &signature.output else {
        return None;
    };
    let syn::Type::Path(path) = &**ty else {
        return None;
    };
    let segments = &path.path.segments;
    (path.qself.is_none() && segments.len() == 2 && segments[0].ident == "Self").then_some(&**ty)
}

/// Every name in some tokens that is in `names` and isn't already part of a
/// longer path or a field, with its place and its full path.
pub(crate) fn uses_of(
    tokens: proc_macro2::TokenStream,
    names: &BTreeMap<String, String>,
    out: &mut Vec<(std::ops::Range<usize>, String)>,
) {
    use proc_macro2::{Spacing, TokenTree};
    let is = |tree: Option<&TokenTree>, c: char| matches!(tree, Some(TokenTree::Punct(p)) if p.as_char() == c);
    let trees: Vec<TokenTree> = tokens.into_iter().collect();
    for (index, tree) in trees.iter().enumerate() {
        match tree {
            TokenTree::Group(group) => uses_of(group.stream(), names, out),
            TokenTree::Ident(ident) => {
                let before = |n: usize| index.checked_sub(n).and_then(|i| trees.get(i));
                let in_path = is(before(1), ':')
                    && matches!(before(2), Some(TokenTree::Punct(p)) if p.as_char() == ':' && p.spacing() == Spacing::Joint);
                if !in_path && !is(before(1), '.') {
                    if let Some(full) = names.get(&ident.to_string()) {
                        out.push((ident.span().byte_range(), full.clone()));
                    }
                }
            }
            _ => {}
        }
    }
}

/// The names that a block's own `use`s bring in, with their full paths. A glob
/// is kept as the name `*`.
pub(crate) fn block_uses(block: &syn::Block) -> BTreeMap<String, String> {
    let mut names = BTreeMap::new();
    for statement in &block.stmts {
        if let syn::Stmt::Item(syn::Item::Use(item)) = statement {
            collect_use("", &item.tree, &mut names);
        }
    }
    names
}

pub(crate) fn collect_use(prefix: &str, tree: &syn::UseTree, names: &mut BTreeMap<String, String>) {
    let join = |name: &str| {
        if prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{prefix}::{name}")
        }
    };
    match tree {
        syn::UseTree::Path(path) => collect_use(&join(&path.ident.to_string()), &path.tree, names),
        syn::UseTree::Name(name) if name.ident == "self" => {
            if let Some(last) = prefix.rsplit("::").next() {
                names.insert(last.to_owned(), prefix.to_owned());
            }
        }
        syn::UseTree::Name(name) => {
            let name = name.ident.to_string();
            names.insert(name.clone(), join(&name));
        }
        syn::UseTree::Rename(rename) => {
            names.insert(rename.rename.to_string(), join(&rename.ident.to_string()));
        }
        syn::UseTree::Group(group) => {
            for item in &group.items {
                collect_use(prefix, item, names);
            }
        }
        syn::UseTree::Glob(_) => {
            names.insert("*".to_owned(), prefix.to_owned());
        }
    }
}

/// Finds a call anywhere in an expression: a function, a method or a macro.
#[derive(Default)]
struct CallFinder {
    found: bool,
}

impl<'ast> Visit<'ast> for CallFinder {
    fn visit_expr_call(&mut self, _: &'ast syn::ExprCall) {
        self.found = true;
    }
    fn visit_expr_method_call(&mut self, _: &'ast syn::ExprMethodCall) {
        self.found = true;
    }
    fn visit_macro(&mut self, _: &'ast syn::Macro) {
        self.found = true;
    }
}

fn has_call(expression: &syn::Expr) -> bool {
    let mut finder = CallFinder::default();
    finder.visit_expr(expression);
    finder.found
}

/// Whether a macro's tokens declare a constant or a static, or hold a `const`
/// block. The tokens are not parsed, so this errs toward yes: `const NAME:`
/// and `const $name:` count, and `*const T` does not.
fn tokens_declare_constant(tokens: proc_macro2::TokenStream) -> bool {
    use proc_macro2::{Delimiter, TokenTree};
    let trees: Vec<TokenTree> = tokens.into_iter().collect();
    for (index, tree) in trees.iter().enumerate() {
        match tree {
            TokenTree::Group(group) => {
                if tokens_declare_constant(group.stream()) {
                    return true;
                }
            }
            TokenTree::Ident(word) if word == "const" || word == "static" => {
                let mut next = index + 1;
                if let Some(TokenTree::Group(group)) = trees.get(next) {
                    if word == "const" && group.delimiter() == Delimiter::Brace {
                        return true;
                    }
                }
                if matches!(trees.get(next), Some(TokenTree::Ident(w)) if w == "mut") {
                    next += 1;
                }
                if matches!(trees.get(next), Some(TokenTree::Punct(p)) if p.as_char() == '$') {
                    next += 1;
                }
                let named = matches!(trees.get(next), Some(TokenTree::Ident(_)));
                let colon =
                    matches!(trees.get(next + 1), Some(TokenTree::Punct(p)) if p.as_char() == ':');
                if named && colon {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// What is known of a `cfg` before the build: Rattle's target is fixed, and
/// the features come from the manifest. `None` means it depends on the build,
/// as `test` and `debug_assertions` do.
pub(crate) fn eval_cfg(meta: &Meta, features: &BTreeSet<String>) -> Option<bool> {
    match meta {
        Meta::Path(path) => match path.get_ident()?.to_string().as_str() {
            "unix" => Some(true),
            "windows" => Some(false),
            _ => None,
        },
        Meta::NameValue(pair) => {
            let key = pair.path.get_ident()?.to_string();
            let Expr::Lit(literal) = &pair.value else {
                return None;
            };
            let Lit::Str(text) = &literal.lit else {
                return None;
            };
            let value = text.value();
            match key.as_str() {
                "feature" => Some(features.contains(&value)),
                "target_os" => Some(value == "linux"),
                "target_arch" => Some(value == "x86_64"),
                "target_family" => Some(value == "unix"),
                "target_pointer_width" => Some(value == "64"),
                "target_endian" => Some(value == "little"),
                "target_feature" => Some(false),
                _ => None,
            }
        }
        Meta::List(list) => {
            let inner = list
                .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
                .ok()?;
            let mut parts = inner.iter().map(|meta| eval_cfg(meta, features));
            match list.path.get_ident()?.to_string().as_str() {
                "all" => parts
                    .try_fold(Some(true), |all, part| match (all, part) {
                        (_, Some(false)) => Err(()),
                        (Some(true), Some(true)) => Ok(Some(true)),
                        _ => Ok(None),
                    })
                    .unwrap_or(Some(false)),
                "any" => parts
                    .try_fold(Some(false), |any, part| match (any, part) {
                        (_, Some(true)) => Err(()),
                        (Some(false), Some(false)) => Ok(Some(false)),
                        _ => Ok(None),
                    })
                    .unwrap_or(Some(true)),
                "not" => parts.next()?.map(|value| !value),
                _ => None,
            }
        }
    }
}

/// Rattle builds a library apart from its tests, so this stops only those.
pub(crate) const TESTS_ONLY: &str = " It is in code for tests, so the crate builds without it.";

/// Whether an item is there only when tests are built.
pub(crate) fn is_for_tests(attributes: &[Attribute]) -> bool {
    attributes.iter().any(|a| {
        a.path().is_ident("test")
            || (a.path().is_ident("cfg")
                && a.parse_args::<Meta>().is_ok_and(|meta| needs_test(&meta)))
    })
}

fn needs_test(meta: &Meta) -> bool {
    match meta {
        Meta::Path(path) => path.is_ident("test"),
        Meta::List(list) if list.path.is_ident("all") => list
            .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
            .is_ok_and(|parts| parts.iter().any(needs_test)),
        _ => false,
    }
}

/// The verdict on an item's `cfg` attributes together.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Gate {
    /// No `cfg`, or all known to hold.
    Open,
    /// Depends on the build.
    Unknown,
    /// Known to be false, so Rattle erases the item before checking it.
    Erased,
}

struct Visitor<'a> {
    features: &'a BTreeSet<String>,
    file: &'a str,
    scan: FileScan,
    seen_words: BTreeSet<&'static str>,
    /// How many enclosing items carry a `cfg`.
    cfg_depth: usize,
    /// How many enclosing items are for tests alone.
    test_depth: usize,
    /// The line of the file's first unsafe block.
    first_unsafe: usize,
    /// For each enclosing block, the names that its own `use`s bring in.
    local_uses: Vec<BTreeMap<String, String>>,
    seen_random_state: bool,
    /// Whether the enclosing impl has type parameters.
    generic_impl: bool,
    /// The type parameters in scope of the enclosing trait or impl.
    type_parameters: Vec<String>,
}

impl Visitor<'_> {
    fn push(
        &mut self,
        rule: &'static str,
        severity: Severity,
        span: Span,
        message: impl Into<String>,
    ) {
        let mut message = message.into();
        let severity = if severity == Severity::Blocker && self.test_depth > 0 {
            message.push_str(TESTS_ONLY);
            Severity::Review
        } else {
            severity
        };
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

    /// `str` and slices may have an impl only of a trait of the same crate, and
    /// with nothing but functions in it (Rattle's `check_unsized_impl`). They
    /// also can't be the argument of most traits (`Feature::UnsizedInHeader`).
    fn check_unsized_impl(&mut self, block: &syn::ItemImpl, path: &syn::Path) {
        let Some(last) = path.segments.last() else {
            return;
        };
        let name = last.ident.to_string();
        let conditional = self.cfg_depth > 0;
        if is_text_or_slice(&block.self_ty) {
            let has_others = block
                .items
                .iter()
                .any(|item| !matches!(item, syn::ImplItem::Fn(_)));
            let message = format!("an impl of `{name}` for `str` or a slice is refused, unless `{name}` is this crate's own trait and the impl has only functions.");
            if has_others {
                self.push("S019", Severity::Blocker, block.self_ty.span(), message);
            } else {
                // Kept only if no trait of that name is declared in the crate.
                self.pend(
                    format!("trait {name}"),
                    "S019",
                    block.self_ty.span(),
                    message,
                    conditional,
                );
            }
            for item in &block.items {
                if let syn::ImplItem::Fn(function) = item {
                    if let Some(ty) = self_associated_result(&function.sig) {
                        self.push(
                            "S018",
                            Severity::Blocker,
                            ty.span(),
                            "`Self::..` as a result is refused in an impl for `str` or a slice. Write the type itself, such as `String` or `Vec<T>`.",
                        );
                    }
                }
            }
        }
        // The library's own `AsRef` and `Borrow` take such arguments.
        if !["AsRef", "AsMut", "Borrow"].contains(&name.as_str()) {
            if let syn::PathArguments::AngleBracketed(arguments) = &last.arguments {
                for argument in &arguments.args {
                    if let syn::GenericArgument::Type(ty) = argument {
                        if is_unsized(ty) {
                            self.push(
                                "S019",
                                Severity::Blocker,
                                ty.span(),
                                format!("`str`, a slice or another type with no size can't be the argument of `{name}`. Write the impl for a reference, such as `{name}<&str>`."),
                            );
                        }
                    }
                }
            }
        }
    }

    /// A constant that is computed from a type parameter, or in a trait from `Self`.
    /// Only passing on a bound's constant as it is works.
    fn check_generic_const(
        &mut self,
        name: &proc_macro2::Ident,
        ty: Option<&syn::Type>,
        value: &Expr,
    ) {
        struct Mentions<'a>(&'a [String], bool);
        impl<'ast> Visit<'ast> for Mentions<'_> {
            fn visit_path(&mut self, path: &'ast syn::Path) {
                if let Some(first) = path.segments.first() {
                    let first = first.ident.to_string();
                    self.1 |=
                        (first == "Self" && path.segments.len() > 1) || self.0.contains(&first);
                }
                visit::visit_path(self, path);
            }
            fn visit_type_path(&mut self, ty: &'ast syn::TypePath) {
                self.1 |= ty.path.is_ident("Self");
                visit::visit_type_path(self, ty);
            }
        }
        if matches!(value, Expr::Path(_) | Expr::Lit(_)) {
            return;
        }
        let mut mentions = Mentions(&self.type_parameters, false);
        mentions.visit_expr(value);
        // A value of the impl's own generic type counts as well, once it is computed.
        if let Some(ty) = ty.filter(|_| self.generic_impl && has_call(value)) {
            mentions.visit_type(ty);
        }
        if mentions.1 {
            self.push(
                "S021",
                Severity::Blocker,
                name.span(),
                format!("the constant `{name}` is computed from a generic parameter, which is refused. Make it a function."),
            );
        }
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
                let mut holds = None;
                if let Some(condition) = parts.next() {
                    self.check_cfg(condition);
                    holds = eval_cfg(condition, self.features);
                }
                if holds == Some(false) {
                    return;
                }
                for applied in parts {
                    if let Meta::List(list) = applied {
                        if list.path.is_ident("derive") {
                            if let Ok(derives) = list
                                .parse_args_with(Punctuated::<syn::Path, Token![,]>::parse_terminated)
                            {
                                for derive in &derives {
                                    self.check_derive(derive, conditional || holds.is_none());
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
        let conditional = self.cfg_depth > 0 || gate(attributes, self.features) == Gate::Unknown;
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

/// The attributes of the expressions that can be statements of their own.
fn attributes_of(expression: &syn::Expr) -> &[Attribute] {
    match expression {
        Expr::Block(e) => &e.attrs,
        Expr::Unsafe(e) => &e.attrs,
        Expr::If(e) => &e.attrs,
        Expr::Match(e) => &e.attrs,
        Expr::Call(e) => &e.attrs,
        Expr::MethodCall(e) => &e.attrs,
        Expr::Return(e) => &e.attrs,
        Expr::Assign(e) => &e.attrs,
        Expr::Macro(e) => &e.attrs,
        Expr::ForLoop(e) => &e.attrs,
        Expr::While(e) => &e.attrs,
        Expr::Loop(e) => &e.attrs,
        _ => &[],
    }
}

fn gate(attributes: &[Attribute], features: &BTreeSet<String>) -> Gate {
    let mut verdict = Gate::Open;
    for attribute in attributes.iter().filter(|a| a.path().is_ident("cfg")) {
        let known = attribute
            .parse_args::<Meta>()
            .ok()
            .and_then(|meta| eval_cfg(&meta, features));
        match known {
            Some(false) => return Gate::Erased,
            Some(true) => {}
            None => verdict = Gate::Unknown,
        }
    }
    verdict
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
        let gate = gate(&file.attrs, self.features);
        if gate == Gate::Erased {
            return;
        }
        self.check_attributes(&file.attrs, false);
        let conditional = gate == Gate::Unknown;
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
        let gate = gate(attributes, self.features);
        if let syn::Item::Mod(module) = item {
            if module.content.is_none() && is_for_tests(attributes) {
                self.scan.test_modules.push(module.ident.to_string());
            }
            if gate == Gate::Open && module.content.is_none() {
                self.scan.open_modules.push(module.ident.to_string());
            }
            if gate != Gate::Open && module.content.is_none() {
                self.scan
                    .cfg_modules
                    .push((module.ident.to_string(), gate == Gate::Erased));
            }
        }
        // Rattle erases what a false `cfg` marks before any other pass, so only
        // the note on the condition itself is kept.
        if gate == Gate::Erased {
            for attribute in attributes.iter().filter(|a| a.path().is_ident("cfg")) {
                if let Ok(meta) = attribute.parse_args::<Meta>() {
                    self.check_cfg(&meta);
                }
            }
            return;
        }
        self.check_attributes(attributes, on_enum);
        // What is inside an item under a `cfg` is under it too.
        let conditional = gate == Gate::Unknown;
        self.cfg_depth += usize::from(conditional);
        let tests = is_for_tests(attributes);
        self.test_depth += usize::from(tests);
        visit::visit_item(self, item);
        self.test_depth -= usize::from(tests);
        self.cfg_depth -= usize::from(conditional);
        if let syn::Item::Struct(syn::ItemStruct { ident, .. })
        | syn::Item::Enum(syn::ItemEnum { ident, .. })
        | syn::Item::Type(syn::ItemType { ident, .. }) = item
        {
            self.scan.declared_macros.push(format!("type {ident}"));
        }
    }

    // Attributes are handled where their item is known, so that `repr` can tell
    // an enum from a struct. Those on fields, variants, methods and statements
    // are reached here instead.
    fn visit_field(&mut self, field: &'ast syn::Field) {
        if gate(&field.attrs, self.features) == Gate::Erased {
            return;
        }
        self.check_attributes(&field.attrs, false);
        visit::visit_field(self, field);
    }

    fn visit_variant(&mut self, variant: &'ast syn::Variant) {
        if gate(&variant.attrs, self.features) == Gate::Erased {
            return;
        }
        self.check_attributes(&variant.attrs, false);
        visit::visit_variant(self, variant);
    }

    fn visit_impl_item_fn(&mut self, function: &'ast syn::ImplItemFn) {
        if gate(&function.attrs, self.features) == Gate::Erased {
            return;
        }
        self.check_attributes(&function.attrs, false);
        self.scan.stats.functions += 1;
        if function.attrs.iter().any(|a| a.path().is_ident("test")) {
            self.scan.stats.tests += 1;
        }
        visit::visit_impl_item_fn(self, function);
    }

    fn visit_trait_item_fn(&mut self, function: &'ast syn::TraitItemFn) {
        if gate(&function.attrs, self.features) == Gate::Erased {
            return;
        }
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

    fn visit_item_const(&mut self, item: &'ast syn::ItemConst) {
        self.scan.needs_const_eval |= has_call(&item.expr);
        visit::visit_item_const(self, item);
    }

    fn visit_impl_item_const(&mut self, item: &'ast syn::ImplItemConst) {
        self.scan.needs_const_eval |= has_call(&item.expr);
        if self.generic_impl {
            self.check_generic_const(&item.ident, Some(&item.ty), &item.expr);
        }
        visit::visit_impl_item_const(self, item);
    }

    fn visit_expr_const(&mut self, block: &'ast syn::ExprConst) {
        self.scan.needs_const_eval = true;
        visit::visit_expr_const(self, block);
    }

    fn visit_type_ptr(&mut self, pointer: &'ast syn::TypePtr) {
        if is_unsized(&pointer.elem) {
            self.push(
                "S015",
                Severity::Blocker,
                pointer.span(),
                "a raw pointer to a type with no size (a slice, `str` or `dyn`) is refused. Keep a thin pointer and a length, or use a reference.",
            );
        }
        visit::visit_type_ptr(self, pointer);
    }

    fn visit_type_path(&mut self, ty: &'ast syn::TypePath) {
        if let Some(last) = ty.path.segments.last() {
            if last.ident == "NonNull" {
                if let syn::PathArguments::AngleBracketed(arguments) = &last.arguments {
                    let unsized_argument = arguments.args.iter().any(
                        |argument| matches!(argument, syn::GenericArgument::Type(inner) if is_unsized(inner)),
                    );
                    if unsized_argument {
                        self.push(
                            "S015",
                            Severity::Blocker,
                            ty.span(),
                            "a `NonNull` to a type with no size (a slice, `str` or `dyn`) is refused. Keep a thin pointer and a length, or use a reference.",
                        );
                    }
                }
            }
        }
        visit::visit_type_path(self, ty);
    }

    fn visit_item_static(&mut self, item: &'ast syn::ItemStatic) {
        self.scan.needs_const_eval |= has_call(&item.expr);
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

    fn visit_trait_item_const(&mut self, item: &'ast syn::TraitItemConst) {
        if let Some((_, value)) = &item.default {
            self.scan.needs_const_eval |= has_call(value);
            self.check_generic_const(&item.ident, None, value);
        }
        visit::visit_trait_item_const(self, item);
    }

    fn visit_item_foreign_mod(&mut self, block: &'ast syn::ItemForeignMod) {
        for item in &block.items {
            if let syn::ForeignItem::Fn(function) = item {
                if let Some(dots) = &function.sig.variadic {
                    self.push(
                        "S028",
                        Severity::Blocker,
                        dots.span(),
                        format!("`{}` takes a variable number of arguments, which is refused. Declare it with the arguments that you pass.", function.sig.ident),
                    );
                }
            }
        }
        if block.unsafety.is_none() {
            self.push(
                "S023",
                Severity::Blocker,
                block.span(),
                "what an `extern` block declares is assumed, so Rattle wants `unsafe extern`.",
            );
        }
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

    fn visit_item_trait(&mut self, item: &'ast syn::ItemTrait) {
        self.scan
            .declared_macros
            .push(format!("trait {}", item.ident));
        let outer = std::mem::replace(&mut self.type_parameters, parameters_of(&item.generics));
        visit::visit_item_trait(self, item);
        self.type_parameters = outer;
    }

    fn visit_item_impl(&mut self, block: &'ast syn::ItemImpl) {
        if let Some((_, path, _)) = &block.trait_ {
            self.check_unsized_impl(block, path);
            match &*block.self_ty {
                syn::Type::TraitObject(_) => self.push(
                    "S016",
                    Severity::Blocker,
                    block.self_ty.span(),
                    "an impl of a trait for a `dyn` is not supported yet. Write it for a pointer, such as `&dyn A` or `Box<dyn A>`.",
                ),
                syn::Type::Path(target) => {
                    let name = target.path.segments.last().map(|s| s.ident.to_string());
                    if let Some(name) = name.filter(|n| OPAQUE_UNSIZED.contains(&n.as_str())) {
                        // The crate may have a type of that name itself.
                        self.pend(
                            format!("type {name}"),
                            "S016",
                            block.self_ty.span(),
                            format!("an impl of a trait for `{name}` is refused, since `{name}` has no size. Write it for `&{name}`."),
                            self.cfg_depth > 0,
                        );
                    }
                }
                _ => {}
            }
            let name = path
                .segments
                .last()
                .map(|s| s.ident.to_string())
                .unwrap_or_default();
            let finals = FINAL_METHODS
                .iter()
                .find(|(trait_name, _)| *trait_name == name)
                .map_or(&[][..], |(_, methods)| *methods);
            for item in &block.items {
                match item {
                    syn::ImplItem::Fn(function) => {
                        let method = function.sig.ident.to_string();
                        if finals.contains(&method.as_str()) {
                            self.push(
                                "S014",
                                Severity::Blocker,
                                function.sig.span(),
                                format!("a written `{name}::{method}` is refused, since Rattle makes that provided method `final`. Delete it, or move its body into a function of its own."),
                            );
                        }
                    }
                    syn::ImplItem::Type(alias) => {
                        if let syn::Type::Path(target) = &alias.ty {
                            let target = target.path.segments.last().map(|s| s.ident.to_string());
                            if let Some(target) =
                                target.filter(|n| OPAQUE_UNSIZED.contains(&n.as_str()))
                            {
                                self.push(
                                    "S016",
                                    Severity::Blocker,
                                    alias.span(),
                                    format!("`type {} = {target}` is refused, since `{target}` has no size. `str` and slices are accepted here, and `{target}` is not.", alias.ident),
                                );
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        let outer = (self.generic_impl, std::mem::take(&mut self.type_parameters));
        self.type_parameters = parameters_of(&block.generics);
        self.generic_impl = !self.type_parameters.is_empty();
        visit::visit_item_impl(self, block);
        (self.generic_impl, self.type_parameters) = outer;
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

    fn visit_block(&mut self, block: &'ast syn::Block) {
        self.local_uses.push(block_uses(block));
        visit::visit_block(self, block);
        self.local_uses.pop();
    }

    // A statement, an arm or an expression under a false `cfg` is erased too.
    fn visit_stmt(&mut self, statement: &'ast syn::Stmt) {
        let attributes = match statement {
            syn::Stmt::Local(local) => &local.attrs[..],
            syn::Stmt::Macro(call) => &call.attrs[..],
            syn::Stmt::Expr(expression, _) => attributes_of(expression),
            syn::Stmt::Item(_) => &[],
        };
        if gate(attributes, self.features) != Gate::Erased {
            visit::visit_stmt(self, statement);
        }
    }

    fn visit_arm(&mut self, arm: &'ast syn::Arm) {
        if gate(&arm.attrs, self.features) != Gate::Erased {
            visit::visit_arm(self, arm);
        }
    }

    fn visit_expr_unsafe(&mut self, block: &'ast syn::ExprUnsafe) {
        self.scan.stats.unsafe_blocks += 1;
        if self.first_unsafe == 0 {
            self.first_unsafe = block.span().start().line;
        }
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
            "include" => self.push(
                "S020",
                Severity::Blocker,
                invocation.span(),
                "Rattle has no `include!`. Write the file's contents in its place.",
            ),
            "include_bytes" => self.push(
                "S006",
                Severity::Blocker,
                invocation.span(),
                "`include_bytes!` is not supported. Check the bytes in as a constant array.",
            ),
            "thread_local" => {
                self.scan.needs_const_eval = true;
                let names: BTreeMap<String, String> =
                    self.local_uses.iter().flatten().map(|(k, v)| (k.clone(), v.clone())).collect();
                let mut found = Vec::new();
                uses_of(invocation.tokens.clone(), &names, &mut found);
                if !found.is_empty() || names.contains_key("*") {
                    self.push(
                        "S017",
                        Severity::Blocker,
                        invocation.span(),
                        "this `thread_local!` uses a name that a `use` in the same block brings in, and Rattle's expansion can't see such names. Move the `use` to the module, or write full paths.",
                    );
                }
            }
            _ => {}
        }
        if tokens_declare_constant(invocation.tokens.clone()) {
            self.scan.needs_const_eval = true;
        }
        visit::visit_macro(self, invocation);
    }

    fn visit_ident(&mut self, ident: &'ast proc_macro2::Ident) {
        let text = ident.to_string();
        let text = text.strip_prefix("r#").unwrap_or(&text);
        if text == "ONCE_INIT" {
            self.push(
                "S024",
                Severity::Blocker,
                ident.span(),
                "Rattle's library has no `ONCE_INIT`. Write `Once::new()`.",
            );
        }
        if text == "RandomState" && !self.seen_random_state {
            self.seen_random_state = true;
            self.push(
                "S035",
                Severity::Review,
                ident.span(),
                "Rattle's `HashMap` and `HashSet` hash with `FoldState` unless told otherwise, so `HashMap::new()` is not a `HashMap<K, V, RandomState>`. Leave the hasher out of the type, or build the map with `with_hasher`.",
            );
        }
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

//! Fixes that touch a crate as a whole, each kept only if Cargo accepts it.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::ops::Range;
use std::path::PathBuf;

use anyhow::Result;
use proc_macro2::{TokenStream, TokenTree};
use syn::spanned::Spanned;

use crate::cargo::{Cargo, Undo};
use crate::finding::Severity;
use crate::manifest::Manifest;
use crate::pin::replace;
use crate::scan::{source_files, Scan};

pub(crate) type Scanner<'a> = dyn Fn(&Manifest) -> Result<Scan> + 'a;

type Edits = Vec<(Range<usize>, String)>;

/// The steps to take before any other edit.
pub(crate) fn all(cargo: &Cargo) -> Result<Vec<String>> {
    let mut done = Vec::new();
    // A crate-wide attribute that only names the crate, which Cargo does as well.
    if unname(cargo)? {
        done.push("S026 dropped `#![crate_name]` and `#![crate_type]`".to_owned());
    }
    let edition = Manifest::load(&cargo.dir)?.edition;
    let old = edition.is_none_or(|e| e == "2015" || e == "2018");
    if old && follow_lint(cargo, "bare_trait_objects")? {
        done.push("S025 wrote `dyn` where an old edition leaves it out".to_owned());
    }
    if old && follow_lint(cargo, "absolute_paths_not_starting_with_crate")? {
        done.push("S029 wrote `crate::` where the 2015 edition leaves it out".to_owned());
    }
    done.extend(inline_module_macros(cargo)?);
    if drop_sized(cargo)? {
        done.push("S037 dropped `Sized` bounds that every associated type has anyway".to_owned());
    }
    let direct = take_directly(cargo)?;
    if direct > 0 {
        done.push(format!(
            "S036 {direct} function(s) of the crate's own take a slice, and not a type that gives one"
        ));
    }
    Ok(done)
}

/// `Box<dyn Fn() + Send + UnwindSafe>` can't be called in Rattle, which knows `Send` and
/// `Sync` there and no other marker. The type then stops being `UnwindSafe` by itself.
pub(crate) fn drop_unwind_markers(cargo: &Cargo) -> Result<Option<String>> {
    struct Objects(Edits);
    impl<'ast> syn::visit::Visit<'ast> for Objects {
        fn visit_type_trait_object(&mut self, object: &'ast syn::TypeTraitObject) {
            let last = |bound: &syn::TypeParamBound| match bound {
                syn::TypeParamBound::Trait(t) => {
                    t.path.segments.last().map(|s| s.ident.to_string())
                }
                _ => None,
            };
            let names: Vec<Option<String>> = object.bounds.iter().map(last).collect();
            let is = |name: &Option<String>, of: &[&str]| {
                name.as_deref().is_some_and(|name| of.contains(&name))
            };
            if is(&names[0], &["Fn", "FnMut", "FnOnce"]) {
                let bounds: Vec<_> = object.bounds.iter().collect();
                for i in 1..bounds.len() {
                    if is(&names[i], &["UnwindSafe", "RefUnwindSafe"]) {
                        // With the `+` before it.
                        let start = bounds[i - 1].span().byte_range().end;
                        let end = bounds[i].span().byte_range().end;
                        self.0.push((start..end, String::new()));
                    }
                }
            }
            syn::visit::visit_type_trait_object(self, object);
        }
    }
    let mut undo = Undo::default();
    let mut count = 0;
    for path in source_files(&cargo.dir) {
        let source = fs::read_to_string(&path)?;
        let Ok(file) = syn::parse_file(&source) else {
            continue;
        };
        let mut objects = Objects(Vec::new());
        syn::visit::Visit::visit_file(&mut objects, &file);
        if !objects.0.is_empty() {
            count += objects.0.len();
            undo.write(&path, replace(&source, objects.0))?;
        }
    }
    if count == 0 {
        return Ok(None);
    }
    if cargo.check().is_err() {
        undo.undo()?;
        return Ok(None);
    }
    Ok(Some(format!(
        "S039 REMOVED {count} `UnwindSafe` marker(s) from boxed closures"
    )))
}

/// `where I::Item: Sized` says nothing in Rust, and Rattle has no such bound.
fn drop_sized(cargo: &Cargo) -> Result<bool> {
    struct Bounds(Edits);
    impl<'ast> syn::visit::Visit<'ast> for Bounds {
        fn visit_where_clause(&mut self, clause: &'ast syn::WhereClause) {
            for pair in clause.predicates.pairs() {
                let syn::WherePredicate::Type(bound) = pair.value() else {
                    continue;
                };
                let of_associated = matches!(&bound.bounded_ty,
                    syn::Type::Path(p) if p.path.segments.len() > 1 || p.qself.is_some());
                let only_sized = bound.bounds.len() == 1
                    && matches!(bound.bounds.first(), Some(syn::TypeParamBound::Trait(t))
                        if t.path.is_ident("Sized") && matches!(t.modifier, syn::TraitBoundModifier::None));
                if of_associated && only_sized {
                    let mut range = pair.value().span().byte_range();
                    if let Some(comma) = pair.punct() {
                        range.end = comma.span().byte_range().end;
                    }
                    self.0.push((range, String::new()));
                }
            }
        }
    }
    let mut undo = Undo::default();
    let mut changed = false;
    for path in source_files(&cargo.dir) {
        let source = fs::read_to_string(&path)?;
        let Ok(file) = syn::parse_file(&source) else {
            continue;
        };
        let mut bounds = Bounds(Vec::new());
        syn::visit::Visit::visit_file(&mut bounds, &file);
        if !bounds.0.is_empty() {
            undo.write(&path, replace(&source, bounds.0))?;
            changed = true;
        }
    }
    if changed && cargo.check().is_err() {
        undo.undo()?;
        return Ok(false);
    }
    Ok(changed)
}

/// `impl Index<Span> for [u8] { .. &self[index.range()] .. }` is refused. The impl goes,
/// and each `bytes[span]` becomes `bytes[(span).range()]`, which is what it did.
/// rustc says where those are. Not for a crate whose users index with its types.
pub(crate) fn write_out_indexing(cargo: &Cargo) -> Result<Option<(String, Indexing)>> {
    let mut undo = Undo::default();
    // By the type of the index: the text before and after it. `$name` in a macro stands for any.
    let mut how = Indexing::new();
    for path in source_files(&cargo.dir) {
        let source = fs::read_to_string(&path)?;
        let Ok(tokens) = source.parse::<TokenStream>() else {
            continue;
        };
        let mut edits = Vec::new();
        index_impls(tokens, &source, &mut how, &mut edits);
        if !edits.is_empty() {
            undo.write(&path, replace(&source, edits))?;
        }
    }
    if how.is_empty() {
        return Ok(None);
    }
    let count = follow_indexing(cargo, &how, false, &mut undo)?;
    if cargo.check().is_ok() {
        let types: Vec<&str> = how.keys().map(String::as_str).collect();
        let said = format!(
            "S038 REMOVED the impls that index a slice by `{}`, and wrote out {count} use(s)",
            types.join("`, `")
        );
        return Ok(Some((said, how)));
    }
    undo.undo()?;
    Ok(None)
}

/// What to write around an index of each type, to index a slice by it.
pub type Indexing = BTreeMap<String, (String, String)>;

/// Writes out each index that rustc no longer takes, in the crate or in its whole tree.
pub(crate) fn follow_indexing(
    cargo: &Cargo,
    how: &Indexing,
    whole_tree: bool,
    undo: &mut Undo,
) -> Result<usize> {
    let mut count = 0;
    for _ in 0..12 {
        let mut by_file: BTreeMap<PathBuf, Edits> = BTreeMap::new();
        for (path, range, by) in cargo.bad_indexes(whole_tree)? {
            let any = how.iter().find(|(name, _)| name.starts_with('$'));
            let Some((before, after)) = how.get(&by).or(any.map(|(_, how)| how)) else {
                continue;
            };
            let edits = by_file.entry(path).or_default();
            edits.push((range.start..range.start, format!("{before}(")));
            edits.push((range.end..range.end, format!("){after}")));
            count += 1;
        }
        if by_file.is_empty() {
            break;
        }
        for (path, edits) in by_file {
            let source = fs::read_to_string(&path)?;
            undo.write(&path, replace(&source, edits))?;
        }
    }
    Ok(count)
}

fn index_impls(tokens: TokenStream, source: &str, how: &mut Indexing, edits: &mut Edits) {
    let trees: Vec<TokenTree> = tokens.into_iter().collect();
    let is_word =
        |i: usize, word: &str| matches!(trees.get(i), Some(TokenTree::Ident(w)) if w == word);
    let place = |i: usize| trees[i].span().byte_range();
    for (at, tree) in trees.iter().enumerate() {
        if let TokenTree::Group(group) = tree {
            index_impls(group.stream(), source, how, edits);
        }
        if !is_word(at, "impl") {
            continue;
        }
        let end = (at..trees.len()).find(|i| {
            matches!(&trees[*i], TokenTree::Group(g) if g.delimiter() == proc_macro2::Delimiter::Brace)
        });
        let Some(end) = end else { continue };
        let Some(on) = (at..end).find(|i| is_word(*i, "for")) else {
            continue;
        };
        let unsized_target = is_word(on + 1, "str")
            || matches!(&trees[on + 1], TokenTree::Group(g) if g.delimiter() == proc_macro2::Delimiter::Bracket);
        let index = (at..on).find(|i| is_word(*i, "Index") || is_word(*i, "IndexMut"));
        let (Some(index), true) = (index, unsized_target) else {
            continue;
        };
        if !is_punct(trees.get(index + 1), '<') || on < index + 4 {
            continue;
        }
        let by = source[place(index + 2).start..place(on - 2).end].to_owned();
        let Some(steps) = index_body(&trees[end]) else {
            continue;
        };
        how.insert(by, steps);
        // The attributes before it, such as a `cfg`, go as well.
        let mut first = at;
        while first >= 2
            && is_punct(trees.get(first - 2), '#')
            && matches!(&trees[first - 1], TokenTree::Group(_))
        {
            first -= 2;
        }
        edits.push((place(first).start..place(end).end, String::new()));
    }
}

/// From `{ .. fn index(&self, i: X) -> .. { &self[i.range()] } }`, what is around `i`.
fn index_body(body: &TokenTree) -> Option<(String, String)> {
    let TokenTree::Group(body) = body else {
        return None;
    };
    let items: Vec<TokenTree> = body.stream().into_iter().collect();
    let function = items.iter().rposition(
        |t| matches!(t, TokenTree::Group(g) if g.delimiter() == proc_macro2::Delimiter::Brace),
    )?;
    let arguments = items.iter().rev().find_map(|t| match t {
        TokenTree::Group(g) if g.delimiter() == proc_macro2::Delimiter::Parenthesis => {
            Some(g.stream().into_iter().collect::<Vec<_>>())
        }
        _ => None,
    })?;
    let colon = arguments.iter().rposition(|t| is_punct(Some(t), ':'))?;
    let name = arguments.get(colon.checked_sub(1)?)?.to_string();
    let TokenTree::Group(inside) = &items[function] else {
        return None;
    };
    let mut index = None;
    let code: Vec<TokenTree> = inside.stream().into_iter().collect();
    for pair in code.windows(2) {
        if let [TokenTree::Ident(word), TokenTree::Group(group)] = pair {
            if word == "self" && group.delimiter() == proc_macro2::Delimiter::Bracket {
                index = Some(group.stream().into_iter().collect::<Vec<_>>());
            }
        }
    }
    let index = index?;
    let at = index.iter().position(|t| t.to_string() == name)?;
    // Used twice, it would be computed twice.
    if index.iter().filter(|t| t.to_string() == name).count() != 1 || code.len() > 5 {
        return None;
    }
    let text = |trees: &[TokenTree]| trees.iter().map(ToString::to_string).collect::<String>();
    Some((text(&index[..at]), text(&index[at + 1..])))
}

/// `fn f<'a, B: ?Sized + AsRef<[u8]>>(b: &'a B)` to `fn f<'a>(b: &'a [u8])`, where only
/// the crate can call it. Rattle doesn't see that `b.as_ref()` lives for all of `'a`.
fn take_directly(cargo: &Cargo) -> Result<usize> {
    struct Functions<'a> {
        source: &'a str,
        found: Vec<Edits>,
    }
    impl Functions<'_> {
        fn look(&mut self, public: bool, signature: &syn::Signature, block: &syn::Block) {
            let mut parameters = signature.generics.params.iter();
            let (Some(syn::GenericParam::Type(ty)), None) = (parameters.next(), parameters.next())
            else {
                return;
            };
            let gives = ty.bounds.iter().find_map(|bound| match bound {
                syn::TypeParamBound::Trait(bound) => {
                    let last = bound.path.segments.last()?;
                    match &last.arguments {
                        syn::PathArguments::AngleBracketed(given) if last.ident == "AsRef" => {
                            given.args.first().map(|a| a.span().byte_range())
                        }
                        _ => None,
                    }
                }
                _ => None,
            });
            let (Some(gives), false, None) = (gives, public, &signature.generics.where_clause)
            else {
                return;
            };
            let mut edits: Edits = vec![(signature.generics.span().byte_range(), String::new())];
            for input in &signature.inputs {
                let syn::FnArg::Typed(input) = input else {
                    continue;
                };
                let (syn::Type::Reference(to), syn::Pat::Ident(name)) = (&*input.ty, &*input.pat)
                else {
                    continue;
                };
                let is_it = matches!(&*to.elem, syn::Type::Path(p) if p.path.is_ident(&ty.ident));
                if to.lifetime.is_none() || !is_it {
                    continue;
                }
                edits.push((
                    to.elem.span().byte_range(),
                    self.source[gives.clone()].to_owned(),
                ));
                let mut calls = Calls(&name.ident, Vec::new());
                syn::visit::Visit::visit_block(&mut calls, block);
                edits.extend(calls.1);
            }
            if edits.len() > 1 {
                self.found.push(edits);
            }
        }
    }
    impl<'ast> syn::visit::Visit<'ast> for Functions<'_> {
        fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
            let public = matches!(item.vis, syn::Visibility::Public(_));
            self.look(public, &item.sig, &item.block);
        }
        fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
            let public = matches!(item.vis, syn::Visibility::Public(_));
            self.look(public, &item.sig, &item.block);
        }
    }
    struct Calls<'a>(&'a syn::Ident, Edits);
    impl<'ast> syn::visit::Visit<'ast> for Calls<'_> {
        fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
            let on_it =
                matches!(&*call.receiver, syn::Expr::Path(path) if path.path.is_ident(self.0));
            if on_it && call.method == "as_ref" {
                self.1.push((call.span().byte_range(), self.0.to_string()));
            }
            syn::visit::visit_expr_method_call(self, call);
        }
    }

    let mut done = 0;
    for path in source_files(&cargo.dir) {
        let source = fs::read_to_string(&path)?;
        let Ok(file) = syn::parse_file(&source) else {
            continue;
        };
        let mut functions = Functions {
            source: &source,
            found: Vec::new(),
        };
        syn::visit::Visit::visit_file(&mut functions, &file);
        let mut kept: Edits = Vec::new();
        for edits in functions.found {
            let mut all = kept.clone();
            all.extend(edits);
            let mut undo = Undo::default();
            undo.write(&path, replace(&source, all.clone()))?;
            if cargo.check().is_ok() {
                kept = all;
                done += 1;
            } else {
                undo.undo()?;
            }
        }
    }
    Ok(done)
}

fn unname(cargo: &Cargo) -> Result<bool> {
    let mut undo = Undo::default();
    let mut changed = false;
    for path in source_files(&cargo.dir) {
        let source = fs::read_to_string(&path)?;
        let Ok(file) = syn::parse_file(&source) else {
            continue;
        };
        let edits: Edits = file
            .attrs
            .iter()
            .filter(|a| a.path().is_ident("crate_name") || a.path().is_ident("crate_type"))
            .map(|a| (a.span().byte_range(), String::new()))
            .collect();
        if !edits.is_empty() {
            undo.write(&path, replace(&source, edits))?;
            changed = true;
        }
    }
    if changed && cargo.check().is_err() {
        undo.undo()?;
        return Ok(false);
    }
    Ok(changed)
}

/// Does what rustc suggests for a lint. Returns whether anything changed.
pub(crate) fn follow_lint(cargo: &Cargo, lint: &str) -> Result<bool> {
    let mut by_file: BTreeMap<PathBuf, Edits> = BTreeMap::new();
    for (path, range, text) in cargo.suggestions(lint)? {
        if path.starts_with(cargo.dir.join("src")) {
            by_file.entry(path).or_default().push((range, text));
        }
    }
    if by_file.is_empty() {
        return Ok(false);
    }
    let mut undo = Undo::default();
    for (path, edits) in by_file {
        let source = fs::read_to_string(&path)?;
        undo.write(&path, replace(&source, edits))?;
    }
    if cargo.check().is_err() {
        undo.undo()?;
        return Ok(false);
    }
    Ok(true)
}

fn is_punct(tree: Option<&TokenTree>, c: char) -> bool {
    matches!(tree, Some(TokenTree::Punct(p)) if p.as_char() == c)
}

/// A macro with no arguments whose body has a `mod name;` is written out where
/// it is called. Rattle finds a module's file only from the crate's own text.
fn inline_module_macros(cargo: &Cargo) -> Result<Vec<String>> {
    let mut bodies: BTreeMap<String, Vec<(PathBuf, String)>> = BTreeMap::new();
    let files = source_files(&cargo.dir);
    for path in &files {
        let source = fs::read_to_string(path)?;
        let Ok(file) = syn::parse_file(&source) else {
            continue;
        };
        for item in &file.items {
            let syn::Item::Macro(item) = item else {
                continue;
            };
            let Some(name) = item
                .ident
                .as_ref()
                .filter(|_| item.mac.path.is_ident("macro_rules"))
            else {
                continue;
            };
            let trees: Vec<TokenTree> = item.mac.tokens.clone().into_iter().collect();
            // `() => { .. }`, and nothing after it but a semicolon.
            let [TokenTree::Group(pattern), _, _, TokenTree::Group(body), rest @ ..] = &trees[..]
            else {
                continue;
            };
            if pattern.stream().is_empty() && rest.len() <= 1 && has_module(body.stream()) {
                let range = body.span_open().byte_range().end..body.span_close().byte_range().start;
                let body = (path.clone(), source[range].to_owned());
                bodies.entry(name.to_string()).or_default().push(body);
            }
        }
    }
    if bodies.is_empty() {
        return Ok(Vec::new());
    }
    let compiled = cargo.compiled_files()?;
    let mut done = Vec::new();
    for (name, mut bodies) in bodies {
        for path in files.iter().filter(|path| compiled.contains(path)) {
            let source = fs::read_to_string(path)?;
            let Ok(file) = syn::parse_file(&source) else {
                continue;
            };
            let mut calls = file.items.iter().filter_map(|item| match item {
                syn::Item::Macro(call) if call.mac.path.is_ident(name.as_str()) => {
                    Some(item.span().byte_range())
                }
                _ => None,
            });
            let (Some(call), None) = (calls.next(), calls.next()) else {
                continue;
            };
            // Two files can each have a macro of that name. The file's own comes first.
            bodies.sort_by_key(|(of, _)| of != path);
            for (_, body) in &bodies {
                let mut undo = Undo::default();
                undo.write(path, replace(&source, vec![(call.clone(), body.clone())]))?;
                if cargo.check().is_ok() {
                    done.push(format!("S022 wrote out `{name}!`, which declares modules"));
                    break;
                }
                undo.undo()?;
            }
        }
    }
    Ok(done)
}

fn has_module(tokens: TokenStream) -> bool {
    let trees: Vec<TokenTree> = tokens.into_iter().collect();
    trees.windows(3).any(|w| {
        matches!(&w[0], TokenTree::Ident(i) if i == "mod")
            && matches!(&w[1], TokenTree::Ident(_))
            && is_punct(Some(&w[2]), ';')
    })
}

/// Makes a function of each associated constant that is computed from a generic
/// parameter: its declarations, its definitions, and every use as `..::NAME`.
pub(crate) fn constants(
    cargo: &Cargo,
    scan: &Scanner,
    bold: bool,
    careful: bool,
) -> Result<Vec<String>> {
    let blocked = || -> Result<BTreeSet<String>> {
        Ok(scan(&Manifest::load(&cargo.dir)?)?
            .findings
            .iter()
            .filter(|f| f.rule == "S021" && f.severity == Severity::Blocker)
            .filter_map(|f| f.message.split('`').nth(1).map(str::to_owned))
            .collect())
    };
    let mut names = blocked()?;
    let mut done = Vec::new();
    if !names.is_empty() && push_down(cargo, &names)? {
        let left = blocked()?;
        let moved: BTreeSet<String> = names.difference(&left).cloned().collect();
        if !moved.is_empty() {
            done.push(
                says(&moved).replace("made functions of", "moved from the trait to its impls"),
            );
        }
        names = left;
    }
    if careful {
        return Ok(done);
    }
    // Making a function of a trait's constant breaks everyone who reads it. An
    // impl for a generic type that has nothing else is the smaller loss.
    if bold && !names.is_empty() {
        let gone = drop_constant_impls(cargo, &names)?;
        if !gone.is_empty() {
            done.extend(gone);
            names = blocked()?;
        }
    }
    if names.is_empty() {
        return Ok(done);
    }
    // One constant is often computed from another, so all of them go first.
    if convert(cargo, &names, false)? {
        done.push(says(&names));
        return Ok(done);
    }
    for name in names {
        let one = BTreeSet::from([name]);
        // In a trait it can't be a `const fn`, and for a static it has to be one.
        if convert(cargo, &one, false)? || convert(cargo, &one, true)? {
            done.push(says(&one));
        }
    }
    Ok(done)
}

/// Deletes `impl<T> Trait for Type<T> { const N: .. = ..; }`, one at a time.
fn drop_constant_impls(cargo: &Cargo, names: &BTreeSet<String>) -> Result<Vec<String>> {
    let mut done = Vec::new();
    for path in source_files(&cargo.dir) {
        let source = fs::read_to_string(&path)?;
        let Ok(file) = syn::parse_file(&source) else {
            continue;
        };
        let mut gone: Edits = Vec::new();
        for item in &file.items {
            let syn::Item::Impl(block) = item else {
                continue;
            };
            let Some((_, of, _)) = &block.trait_ else {
                continue;
            };
            let only_constants = !block.items.is_empty()
                && block.items.iter().all(
                    |i| matches!(i, syn::ImplItem::Const(c) if names.contains(&c.ident.to_string())),
                );
            if !only_constants || block.generics.type_params().next().is_none() {
                continue;
            }
            let mut edits = gone.clone();
            edits.push((block.span().byte_range(), String::new()));
            let mut undo = Undo::default();
            undo.write(&path, replace(&source, edits.clone()))?;
            if cargo.check().is_ok() {
                gone = edits;
                done.push(format!(
                    "S021 REMOVED `impl {} for {}`, which only has computed constants",
                    &source[of.span().byte_range()],
                    &source[block.self_ty.span().byte_range()]
                ));
            } else {
                undo.undo()?;
            }
        }
    }
    Ok(done)
}

/// Writes a trait's computed constants out in each impl instead. There `Self` is
/// a type that is known, unless the impl is generic itself. The API stays as it was.
fn push_down(cargo: &Cargo, names: &BTreeSet<String>) -> Result<bool> {
    // By trait: each constant's name and its text.
    let mut defaults: Defaults = BTreeMap::new();
    let mut undo = Undo::default();
    let files = source_files(&cargo.dir);
    for path in &files {
        let source = fs::read_to_string(path)?;
        let Ok(file) = syn::parse_file(&source) else {
            continue;
        };
        let mut traits = Traits {
            source: &source,
            names,
            defaults: &mut defaults,
            edits: Vec::new(),
        };
        syn::visit::Visit::visit_file(&mut traits, &file);
        let edits = traits.edits;
        if !edits.is_empty() {
            undo.write(path, replace(&source, edits))?;
        }
    }
    if defaults.is_empty() {
        return Ok(false);
    }
    for path in &files {
        let source = fs::read_to_string(path)?;
        let Ok(tokens) = source.parse::<TokenStream>() else {
            continue;
        };
        let mut edits = Vec::new();
        add_to_impls(tokens, &defaults, &mut edits);
        if !edits.is_empty() {
            undo.write(path, replace(&source, edits))?;
        }
    }
    if cargo.check().is_ok() {
        return Ok(true);
    }
    undo.undo()?;
    Ok(false)
}

type Defaults = BTreeMap<String, Vec<(String, String)>>;

struct Traits<'a> {
    source: &'a str,
    names: &'a BTreeSet<String>,
    defaults: &'a mut Defaults,
    edits: Edits,
}

impl<'ast> syn::visit::Visit<'ast> for Traits<'_> {
    fn visit_item_trait(&mut self, item: &'ast syn::ItemTrait) {
        for inner in &item.items {
            let syn::TraitItem::Const(constant) = inner else {
                continue;
            };
            let name = constant.ident.to_string();
            let Some((equals, value)) = &constant.default else {
                continue;
            };
            if !self.names.contains(&name) {
                continue;
            }
            let ty = &self.source[constant.ty.span().byte_range()];
            let text = &self.source[value.span().byte_range()];
            self.defaults
                .entry(item.ident.to_string())
                .or_default()
                .push((name.clone(), format!("const {name}: {ty} = {text};")));
            let end = value.span().byte_range().end;
            self.edits
                .push((equals.span().byte_range().start..end, String::new()));
        }
    }
}

/// Finds `impl .. Trait for .. { .. }` in plain tokens, so also in a macro's rules.
fn add_to_impls(tokens: TokenStream, defaults: &Defaults, edits: &mut Edits) {
    let trees: Vec<TokenTree> = tokens.into_iter().collect();
    for (index, tree) in trees.iter().enumerate() {
        match tree {
            TokenTree::Group(group) => add_to_impls(group.stream(), defaults, edits),
            TokenTree::Ident(word) if word == "impl" => {
                let mut of = None;
                for later in index + 1..trees.len() {
                    match &trees[later] {
                        TokenTree::Ident(word) if word == "for" && of.is_none() => {
                            if let Some(TokenTree::Ident(name)) = trees.get(later - 1) {
                                of = defaults.get(&name.to_string());
                            }
                        }
                        TokenTree::Group(body)
                            if body.delimiter() == proc_macro2::Delimiter::Brace =>
                        {
                            // Only what the impl declares, not what it uses.
                            let inside: Vec<TokenTree> = body.stream().into_iter().collect();
                            let written: BTreeSet<String> = inside
                                .windows(2)
                                .filter_map(|pair| match pair {
                                    [TokenTree::Ident(word), TokenTree::Ident(name)]
                                        if word == "const" =>
                                    {
                                        Some(name.to_string())
                                    }
                                    _ => None,
                                })
                                .collect();
                            let missing: String = of
                                .into_iter()
                                .flatten()
                                .filter(|(name, _)| !written.contains(name))
                                .map(|(_, text)| format!("    {text}\n"))
                                .collect();
                            if !missing.is_empty() {
                                let end = body.span_close().byte_range().start;
                                edits.push((end..end, missing));
                            }
                            break;
                        }
                        TokenTree::Punct(p) if p.as_char() == ';' => break,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
}

fn says(names: &BTreeSet<String>) -> String {
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    format!(
        "S021 made functions of the constants `{}`",
        names.join("`, `")
    )
}

fn convert(cargo: &Cargo, names: &BTreeSet<String>, constant: bool) -> Result<bool> {
    let mut undo = Undo::default();
    for path in source_files(&cargo.dir) {
        let source = fs::read_to_string(&path)?;
        let Ok(tokens) = source.parse::<TokenStream>() else {
            continue;
        };
        let mut edits = Vec::new();
        constants_in(tokens, names, constant, &mut edits);
        if !edits.is_empty() {
            undo.write(&path, replace(&source, edits))?;
        }
    }
    if cargo.check().is_ok() {
        return Ok(true);
    }
    undo.undo()?;
    Ok(false)
}

fn constants_in(tokens: TokenStream, names: &BTreeSet<String>, constant: bool, edits: &mut Edits) {
    let trees: Vec<TokenTree> = tokens.into_iter().collect();
    for (index, tree) in trees.iter().enumerate() {
        match tree {
            TokenTree::Group(group) => constants_in(group.stream(), names, constant, edits),
            TokenTree::Ident(ident) if names.contains(&ident.to_string()) => {
                let before = index.checked_sub(1).and_then(|i| trees.get(i));
                let place = ident.span().byte_range();
                if matches!(before, Some(TokenTree::Ident(word)) if word == "const")
                    && is_punct(trees.get(index + 1), ':')
                {
                    // `const N: T = e;` to `fn N() -> T { e }`, and `const N: T;` to `fn N() -> T;`.
                    let at = |i: usize| trees[i].span().byte_range();
                    let word = if constant { "const fn" } else { "fn" };
                    edits.push((at(index - 1), word.to_owned()));
                    // The attributes go before `pub` or `pub(..)`, if there is one.
                    let is_pub = |i: usize| matches!(&trees[i], TokenTree::Ident(w) if w == "pub");
                    let first = match index {
                        3.. if is_pub(index - 3)
                            && matches!(&trees[index - 2], TokenTree::Group(_)) =>
                        {
                            index - 3
                        }
                        2.. if is_pub(index - 2) => index - 2,
                        _ => index - 1,
                    };
                    let start = at(first).start;
                    edits.push((at(index + 1), "() ->".to_owned()));
                    let mut opened = false;
                    for later in index + 2..trees.len() {
                        if !opened && is_punct(trees.get(later), '=') {
                            edits.push((at(later), "{".to_owned()));
                            opened = true;
                        } else if is_punct(trees.get(later), ';') {
                            if opened {
                                edits.push((at(later), "}".to_owned()));
                            }
                            break;
                        }
                    }
                    // A function with no body can't be inlined.
                    let inline = if opened { "#[inline(always)] " } else { "" };
                    edits.push((start..start, format!("#[allow(non_snake_case)] {inline}")));
                } else if is_punct(before, ':')
                    && index >= 2
                    && is_punct(trees.get(index - 2), ':')
                    && !matches!(trees.get(index + 1), Some(TokenTree::Group(g)) if g.delimiter() == proc_macro2::Delimiter::Parenthesis)
                {
                    edits.push((place.end..place.end, "()".to_owned()));
                }
            }
            _ => {}
        }
    }
}

use std::fs;
use std::path::{Path, PathBuf};

use r2r::finding::Severity;
use r2r::manifest::Manifest;
use r2r::port::{self, Options, Root};
use r2r::rules::{scan_file, scan_file_with};
use r2r::scan::{scan_crate, Scan};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn scan(name: &str) -> (Manifest, Scan) {
    let manifest = Manifest::load(&fixture(name)).unwrap();
    let scan = scan_crate(&manifest).unwrap();
    (manifest, scan)
}

fn rules(scan: &Scan, severity: Severity) -> Vec<&'static str> {
    let mut rules: Vec<_> = scan
        .findings
        .iter()
        .filter(|f| f.severity == severity)
        .map(|f| f.rule)
        .collect();
    rules.dedup();
    rules
}

fn options(out: &Path) -> Options {
    Options {
        out: out.to_path_buf(),
        rattle: "../rattle/rattle".to_owned(),
        root: None,
        edition: None,
        features: Vec::new(),
        default_features: true,
        force: false,
        deps: Vec::new(),
        module: true,
    }
}

#[test]
fn a_clean_crate_is_ready() {
    let (_, scan) = scan("clean");
    assert!(scan.ready, "{:#?}", scan.findings);
    assert_eq!(scan.blockers, 0);
    assert_eq!(scan.reviews, 0);
    assert_eq!(scan.stats.files, 2);
    assert_eq!(scan.stats.tests, 1);
    assert!(
        scan.needs_const_eval,
        "the thread_local! asks for const_eval"
    );
}

#[test]
fn every_blocker_is_found_with_its_line() {
    let (_, scan) = scan("blocked");
    assert!(!scan.ready);

    let found: Vec<(&str, usize)> = scan
        .findings
        .iter()
        .filter(|f| f.severity == Severity::Blocker && f.file == "src/lib.rs")
        .map(|f| (f.rule, f.line))
        .collect();
    for expected in [
        ("S005", 1),  // use core::arch
        ("S011", 3),  // use std::process::Command
        ("S001", 5),  // static mut
        ("S002", 7),  // union
        ("S003", 12), // repr(packed)
        ("S003", 18), // repr(C) on an enum
        ("S007", 24), // derive(Serialize), derive(Deserialize)
        ("S008", 29), // #[tokio::main]
        ("S009", 38), // extern "system"
        ("S009", 42), // a static in an extern block
        ("S014", 52), // clone_from
        ("S006", 57), // include_bytes!
        ("S004", 61), // asm!
    ] {
        assert!(
            found.contains(&expected),
            "missing {expected:?} in {found:#?}"
        );
    }

    let manifest: Vec<_> = scan
        .findings
        .iter()
        .filter(|f| f.file == "Cargo.toml")
        .map(|f| f.rule)
        .collect();
    assert_eq!(manifest, ["M001", "M003", "M004"]);
}

#[test]
fn reviews_and_notes_are_separate_from_blockers() {
    let (_, scan) = scan("blocked");
    let reviews = rules(&scan, Severity::Review);
    assert!(reviews.contains(&"S031"), "target_feature: {reviews:?}");
    assert!(reviews.contains(&"S033"), "use std::io::*: {reviews:?}");
    assert!(reviews.contains(&"S013"), "foreign code: {reviews:?}");
    let notes = rules(&scan, Severity::Info);
    assert!(notes.contains(&"S030"), "cfg(target_os): {notes:?}");
    assert!(notes.contains(&"S040"), "the name `gen`: {notes:?}");
}

#[test]
fn repr_c_is_fine_on_a_struct() {
    let scan = scan_file(
        "src/lib.rs",
        "#[repr(C)] struct A { a: u8 }\n#[repr(u8)] enum B { X }\n#[repr(align(8))] struct C(u8);",
    );
    assert!(scan.findings.is_empty(), "{:#?}", scan.findings);
}

#[test]
fn a_macro_rules_of_the_same_name_clears_a_derive() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("src")).unwrap();
    fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"d\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("src/lib.rs"),
        "mod m;\n#[derive(Count)]\nstruct A;\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("src/m.rs"),
        "macro_rules! Count { () => {}; }\n",
    )
    .unwrap();
    let manifest = Manifest::load(dir.path()).unwrap();
    assert!(scan_crate(&manifest).unwrap().ready);

    fs::write(dir.path().join("src/m.rs"), "").unwrap();
    let scan = scan_crate(&manifest).unwrap();
    assert_eq!(rules(&scan, Severity::Blocker), ["S007"]);
}

#[test]
fn a_cfg_decides_what_a_macro_under_it_is() {
    let source = "#[cfg(feature = \"serde\")]\n#[derive(Serialize)]\nstruct A;\n#[cfg_attr(feature = \"serde\", derive(Deserialize))]\nstruct B;\n#[cfg(test)]\n#[derive(Arbitrary)]\nstruct C;\n#[derive(Serialize)]\nstruct D;\n";
    let found = |features: &[&str]| -> Vec<(Severity, usize)> {
        let features = features.iter().map(|f| f.to_string()).collect();
        scan_file_with("src/lib.rs", source, &features)
            .pending
            .iter()
            .map(|(_, f)| (f.severity, f.line))
            .collect()
    };
    // With the feature off, Rattle erases A and B's derive. `test` depends on the build.
    assert_eq!(found(&[]), [(Severity::Review, 7), (Severity::Blocker, 9)]);
    assert_eq!(
        found(&["serde"]),
        [
            (Severity::Blocker, 2),
            (Severity::Blocker, 4),
            (Severity::Review, 7),
            (Severity::Blocker, 9)
        ]
    );
}

#[test]
fn what_a_false_cfg_marks_is_not_scanned() {
    assert_eq!(blockers("#[cfg(windows)]\nstatic mut A: u8 = 0;\n#[cfg(not(unix))]\nunion B { a: u8 }\n#[cfg(all(unix, target_feature = \"avx2\"))]\nmod m { static mut C: u8 = 0; }"), []);
    assert_eq!(blockers("#[cfg(unix)]\nstatic mut A: u8 = 0;\n#[cfg(any(windows, target_os = \"linux\"))]\nunion B { a: u8 }"), [("S001", 1), ("S002", 3)]);
}

#[test]
fn a_file_that_does_not_parse_is_reported_and_not_fatal() {
    let scan = scan_file("src/lib.rs", "fn broken( {");
    assert_eq!(scan.findings.len(), 1);
    assert_eq!(scan.findings[0].rule, "S000");
}

#[test]
fn features_follow_what_they_enable() {
    let (manifest, _) = scan("clean");
    assert_eq!(manifest.enabled_features(&[], true), ["extra", "loud"]);
    assert_eq!(manifest.enabled_features(&[], false), Vec::<String>::new());
    assert_eq!(
        manifest.enabled_features(&["quiet".to_owned()], false),
        ["quiet"]
    );
}

#[test]
fn an_optional_dependency_blocks_only_when_a_default_feature_turns_it_on() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("src")).unwrap();
    fs::write(dir.path().join("src/lib.rs"), "").unwrap();
    let toml = |default: &str| {
        format!(
            "[package]\nname = \"o\"\nedition = \"2024\"\n[dependencies]\nserde = {{ version = \"1\", optional = true }}\nlibm = {{ version = \"0.2\", optional = true }}\n[features]\ndefault = [{default}]\njson = [\"dep:serde\"]\n"
        )
    };
    fs::write(dir.path().join("Cargo.toml"), toml("")).unwrap();
    let manifest = Manifest::load(dir.path()).unwrap();
    assert!(manifest.dependencies.is_empty());
    assert!(scan_crate(&manifest).unwrap().ready);

    fs::write(dir.path().join("Cargo.toml"), toml("\"json\", \"libm\"")).unwrap();
    let manifest = Manifest::load(dir.path()).unwrap();
    assert_eq!(manifest.dependencies, ["libm", "serde"]);
    assert_eq!(scan_crate(&manifest).unwrap().blockers, 2);
}

#[test]
fn what_is_inside_a_cfg_module_is_conditional_too() {
    let scan = scan_file(
        "src/lib.rs",
        "mod m {\n    #![cfg(test)]\n    #[potted]\n    pub struct Lemon;\n}\n#[potted]\nstruct Lime;\n",
    );
    let found: Vec<_> = scan
        .pending
        .iter()
        .map(|(_, f)| (f.severity, f.line))
        .collect();
    assert_eq!(found, [(Severity::Review, 3), (Severity::Blocker, 6)]);
}

fn blockers(source: &str) -> Vec<(&'static str, usize)> {
    let scan = scan_file("src/lib.rs", source);
    // A file alone declares none of the names that a pending finding waits for.
    let pending = scan
        .pending
        .iter()
        .filter(|(name, _)| name.starts_with("type "));
    scan.findings
        .iter()
        .chain(pending.map(|(_, finding)| finding))
        .filter(|f| f.severity == Severity::Blocker)
        .map(|f| (f.rule, f.line))
        .collect()
}

// Each case below was built with Rattle 3237c14, which refused or accepted it as stated.
#[test]
fn a_raw_pointer_to_an_unsized_type_is_a_blocker() {
    assert_eq!(
        blockers("pub fn f(p: *const [u8]) -> *const [u8] { p }"),
        [("S015", 1), ("S015", 1)]
    );
    assert_eq!(blockers("pub fn f(p: *mut [u8]) {}"), [("S015", 1)]);
    assert_eq!(blockers("pub fn f(p: *const str) {}"), [("S015", 1)]);
    assert_eq!(
        blockers("pub fn f(p: *const dyn std::fmt::Debug) {}"),
        [("S015", 1)]
    );
    assert_eq!(
        blockers("pub fn f(p: std::ptr::NonNull<[u8]>) {}"),
        [("S015", 1)]
    );
    assert_eq!(
        blockers("fn f(w: &[u8]) -> &[u8] {\n unsafe { &*(w as *const [u8]) }\n}"),
        [("S015", 2)]
    );
    // Accepted: a thin raw pointer, and an unsized type behind a reference, a Box or an Rc.
    assert_eq!(
        blockers("pub fn f(p: *const u8) -> *const i8 { p as *const i8 }"),
        []
    );
    assert_eq!(
        blockers("pub fn f(a: Box<[u8]>, b: std::rc::Rc<str>, c: &std::path::Path) {}"),
        []
    );
}

#[test]
fn a_trait_impl_for_an_unsized_library_type_is_a_blocker() {
    assert_eq!(
        blockers("trait T {}\nimpl T for std::ffi::OsStr {}"),
        [("S016", 2)]
    );
    assert_eq!(
        blockers("trait T {}\nimpl T for std::path::Path {}"),
        [("S016", 2)]
    );
    assert_eq!(blockers("trait T {}\nimpl T for CStr {}"), [("S016", 2)]);
    assert_eq!(
        blockers("trait T {}\nimpl T for dyn std::fmt::Debug {}"),
        [("S016", 2)]
    );
    // Accepted: `str` and slices.
    assert_eq!(
        blockers("trait T {}\nimpl T for str {}\nimpl T for [u8] {}"),
        []
    );
}

#[test]
fn a_constant_that_calls_a_function_asks_for_const_eval() {
    let needs = |source: &str| scan_file("src/lib.rs", source).needs_const_eval;
    assert!(needs("pub const N: u32 = 1000u32.ilog10();"));
    assert!(needs("pub const N: usize = std::mem::size_of::<u64>();"));
    assert!(needs("static S: Vec<u8> = Vec::new();"));
    assert!(needs("struct A; impl A { const N: u32 = f(); }"));
    assert!(needs("fn f() -> u32 { const { 1 + 1 } }"));
    assert!(needs(
        "macro_rules! m { ($t:ty) => { const _: () = { assert!(true); }; }; }"
    ));
    assert!(needs(
        "macro_rules! m { ($n:ident) => { const $n: u32 = g(); }; }"
    ));
    assert!(!needs("pub const M: u32 = u32::MAX / 2 + 1;"));
    assert!(!needs(
        "macro_rules! m { ($t:ty) => { fn f(p: *const $t) {} }; }"
    ));
    assert!(!needs("pub fn f() -> u32 { g() }"));
}

#[test]
fn unsafe_blocks_are_one_review_for_each_file() {
    let scan = scan_file(
        "src/lib.rs",
        "fn f(v: &[u8]) -> u8 {\n unsafe { *v.as_ptr() }\n}\nfn g() { unsafe {} }",
    );
    let found: Vec<_> = scan
        .findings
        .iter()
        .map(|f| (f.rule, f.severity, f.line))
        .collect();
    assert_eq!(found, [("S034", Severity::Review, 2)]);
}

#[test]
fn a_file_of_a_cfg_module_is_conditional() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("src/engine/tests")).unwrap();
    fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"c\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(dir.path().join("src/lib.rs"), "mod engine;\n").unwrap();
    fs::write(
        dir.path().join("src/engine.rs"),
        "#[cfg(test)]\nmod tests;\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("src/engine/tests.rs"),
        "mod deep;\n#[rstest]\nfn a() {}\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("src/engine/tests/deep.rs"),
        "#[rstest]\nfn b() {}\n",
    )
    .unwrap();
    let manifest = Manifest::load(dir.path()).unwrap();
    let scan = scan_crate(&manifest).unwrap();
    assert!(scan.ready, "{:#?}", scan.findings);
    assert_eq!(scan.reviews, 2);

    fs::write(dir.path().join("src/engine.rs"), "mod tests;\n").unwrap();
    assert_eq!(scan_crate(&manifest).unwrap().blockers, 2);
}

#[test]
fn a_root_outside_src_is_a_blocker() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"r\"\n[lib]\npath = \"lib.rs\"\n",
    )
    .unwrap();
    fs::write(dir.path().join("lib.rs"), "").unwrap();
    let manifest = Manifest::load(dir.path()).unwrap();
    let scan = scan_crate(&manifest).unwrap();
    assert_eq!(rules(&scan, Severity::Blocker), ["M010"]);
}

#[test]
fn a_written_final_method_is_a_blocker() {
    assert_eq!(blockers("impl PartialEq for A {\n fn eq(&self, o: &A) -> bool { true }\n fn ne(&self, o: &A) -> bool { false }\n}"), [("S014", 3)]);
    assert_eq!(blockers("impl PartialOrd for A {\n fn partial_cmp(&self, o: &A) -> Option<Ordering> { None }\n fn lt(&self, o: &A) -> bool { false }\n}"), [("S014", 3)]);
    assert_eq!(blockers("impl Ord for A {\n fn cmp(&self, o: &A) -> Ordering { todo!() }\n fn max(self, o: A) -> A { o }\n}"), [("S014", 3)]);
    // Accepted: an Iterator may write size_hint and nth.
    assert_eq!(blockers("impl Iterator for I { type Item = u8; fn next(&mut self) -> Option<u8> { None } fn size_hint(&self) -> (usize, Option<usize>) { (0, None) } }"), []);
}

#[test]
fn an_associated_type_can_be_str_but_not_path() {
    assert_eq!(blockers("impl Deref for S {\n type Target = std::path::Path;\n fn deref(&self) -> &Path { &self.0 }\n}"), [("S016", 2)]);
    assert_eq!(
        blockers("impl Deref for S { type Target = str; fn deref(&self) -> &str { &self.0 } }"),
        []
    );
    assert_eq!(
        blockers("impl Deref for S { type Target = [u8]; fn deref(&self) -> &[u8] { &self.0 } }"),
        []
    );
}

#[test]
fn a_thread_local_beside_a_local_use_is_a_blocker() {
    assert_eq!(
        blockers("fn f() -> u64 {\n use std::cell::Cell;\n thread_local! { static X: Cell<u64> = const { Cell::new(0) }; }\n X.with(|c| c.get())\n}"),
        [("S017", 3)]
    );
    assert_eq!(
        blockers("use std::cell::Cell;\nfn f() -> u64 {\n thread_local! { static X: Cell<u64> = const { Cell::new(0) }; }\n X.with(|c| c.get())\n}"),
        []
    );
}

#[test]
fn random_state_is_a_review() {
    let scan = scan_file("src/lib.rs", "use std::collections::hash_map::RandomState;\nfn f() -> HashMap<u8, u8, RandomState> { HashMap::new() }");
    let found: Vec<_> = scan
        .findings
        .iter()
        .map(|f| (f.rule, f.severity, f.line))
        .collect();
    assert_eq!(found, [("S035", Severity::Review, 1)]);
}

#[test]
fn rule_names_are_identifiers() {
    assert_eq!(port::rule_name("word-frequency"), "word_frequency");
    assert_eq!(port::rule_name("2fast"), "_2fast");
    assert_eq!(port::rule_name("gen"), "gen_crate");
}

#[test]
fn port_writes_a_rattle_crate() {
    let (manifest, scan) = scan("clean");
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    let ported = port::port(&manifest, &scan, &options(&out)).unwrap();

    assert_eq!(ported.rule, "rattle_binary");
    assert_eq!(ported.files, 2);
    assert_eq!(
        fs::read_to_string(out.join("src/count.rs")).unwrap(),
        fs::read_to_string(fixture("clean").join("src/count.rs")).unwrap(),
        "sources move byte for byte"
    );
    assert_eq!(
        fs::read_to_string(out.join("BUILD.bazel")).unwrap(),
        r#"# Generated by r2r from Cargo.toml. Edit freely.

load("@rattle//bazel:rules.bzl", "rattle_binary")

rattle_binary(
    name = "word_frequency",
    crate_edition = "2021",
    crate_features = ["extra", "loud"],
    const_eval = True,  # a constant here calls a function
    deps = ["@rattle//library/std"],
)
"#
    );
    assert!(fs::read_to_string(out.join("MODULE.bazel"))
        .unwrap()
        .contains("path = \"../rattle/rattle\""));
    assert_eq!(
        fs::read_to_string(out.join(".bazelversion")).unwrap(),
        "9.3.1\n"
    );
    assert!(out.join("r2r.json").is_file());
}

#[test]
fn port_refuses_a_blocked_crate_unless_forced() {
    let (manifest, scan) = scan("blocked");
    let dir = tempfile::tempdir().unwrap();
    let mut options = options(&dir.path().join("out"));
    let error = port::port(&manifest, &scan, &options).unwrap_err();
    assert!(error.to_string().contains("blocker"), "{error}");

    options.force = true;
    let ported = port::port(&manifest, &scan, &options).unwrap();
    assert_eq!(ported.rule, "rattle_library");
    assert!(ported.build_file.contains("crate_edition = \"2018\""));
}

#[test]
fn a_crate_with_both_roots_needs_a_choice() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("src")).unwrap();
    fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"both\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(dir.path().join("src/lib.rs"), "pub fn f() {}\n").unwrap();
    fs::write(dir.path().join("src/main.rs"), "fn main() {}\n").unwrap();
    let manifest = Manifest::load(dir.path()).unwrap();
    let scan = scan_crate(&manifest).unwrap();

    let out = dir.path().join("out");
    let mut options = options(&out);
    assert!(port::port(&manifest, &scan, &options).is_err());

    options.root = Some(Root::Lib);
    let ported = port::port(&manifest, &scan, &options).unwrap();
    assert_eq!(ported.rule, "rattle_library");
    assert!(out.join("src/lib.rs").is_file());
    assert!(
        !out.join("src/main.rs").exists(),
        "the other root stays behind"
    );
    assert!(
        !ported.build_file.contains("crate_edition"),
        "2024 is Rattle's default"
    );
}

fn fixed(source: &str) -> String {
    let edits = r2r::fix::edits(source, Path::new("."));
    let edits: Vec<_> = edits.iter().collect();
    r2r::fix::apply(source, &edits)
}

// Rattle's `check_unsized_impl` (compiler/resolve/src/headers/sizes.rt).
#[test]
fn an_impl_for_str_needs_a_trait_of_the_crate() {
    let ready = |source: &str| {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("src")).unwrap();
        fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"u\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(dir.path().join("src/lib.rs"), source).unwrap();
        scan_crate(&Manifest::load(dir.path()).unwrap())
            .unwrap()
            .ready
    };
    assert!(ready(
        "trait T { fn f(&self); } impl T for str { fn f(&self) {} }"
    ));
    assert!(!ready(
        "impl PartialEq<A> for str { fn eq(&self, _: &A) -> bool { true } }"
    ));
    assert!(!ready(
        "trait T { type X; } impl T for [u8] { type X = u8; }"
    ));
    assert!(!ready(
        "impl PartialEq<str> for A { fn eq(&self, _: &str) -> bool { true } }"
    ));
    assert!(ready(
        "impl PartialEq<&str> for A { fn eq(&self, _: &&str) -> bool { true } }"
    ));
}

#[test]
fn fixes_keep_everything_else_as_it_was() {
    assert_eq!(
        fixed("impl Clone for A {\n    fn clone(&self) -> A { A }\n\n    /// Fast.\n    #[inline]\n    fn clone_from(&mut self, _: &A) {}\n}\n"),
        "impl Clone for A {\n    fn clone(&self) -> A { A }\n\n}\n"
    );
    assert_eq!(
        fixed("extern \"system\" fn f() {} // çok"),
        "extern \"C\" fn f() {} // çok"
    );
    assert_eq!(
        fixed("// é\nfn f(w: &[M]) -> &[u8] { unsafe { &*(w as *const [M] as *const [u8]) } }"),
        "// é\nfn f(w: &[M]) -> &[u8] { unsafe { core::slice::from_raw_parts(w.as_ptr().cast::<u8>(), w.len()) } }"
    );
    // A call would run twice, so it is left alone.
    let call = "fn f() -> &'static [u8] { unsafe { &*(g() as *const [u8]) } }";
    assert_eq!(fixed(call), call);
    assert_eq!(
        fixed("impl K for str { fn k(&self) -> Self::Owned { self.into() } }"),
        "impl K for str { fn k(&self) -> String { self.into() } }"
    );
}

#[test]
fn a_fixed_thread_local_is_no_longer_a_blocker() {
    let source = "fn f() -> u64 {\n use std::cell::Cell;\n thread_local! { static X: Cell<u64> = const { Cell::new(0) }; }\n X.with(|c| c.get())\n}";
    let after = fixed(source);
    assert!(
        after.contains("static X: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };"),
        "{after}"
    );
    assert_eq!(blockers(&after), []);
}

#[test]
fn fix_writes_a_copy_and_leaves_the_crate_alone() {
    let dir = tempfile::tempdir().unwrap();
    let krate = dir.path().join("krate");
    fs::create_dir_all(&krate).unwrap();
    let toml = "[package]\nname = \"k\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\n[workspace]\n";
    let source = "#[derive(Debug)]\npub struct A(pub u8);\nimpl PartialEq for A {\n    fn eq(&self, o: &A) -> bool { self.0 == o.0 }\n    fn ne(&self, o: &A) -> bool { self.0 != o.0 }\n}\n#[test]\nfn t() { assert_ne!(A(1), A(2)); }\n";
    fs::write(krate.join("Cargo.toml"), toml).unwrap();
    fs::write(krate.join("lib.rs"), source).unwrap();
    let report = r2r::fix::fix(&r2r::fix::Options {
        path: krate.clone(),
        out: dir.path().join("out"),
        features: Vec::new(),
        default_features: true,
        test: true,
        careful: false,
        bold: false,
        target: None,
    })
    .unwrap();
    assert!(report.after.ready, "{}", report.human());
    assert_eq!(report.moved_root.as_deref(), Some("lib.rs"));
    assert_eq!(report.kept.len(), 1);
    assert_eq!(report.tests, r2r::fix::Tests::Same(1));
    assert_eq!(fs::read_to_string(krate.join("lib.rs")).unwrap(), source);
    assert!(!krate.join("target").exists());
}

#[test]
fn a_statement_under_a_false_cfg_is_not_scanned() {
    assert_eq!(blockers("fn f() { unsafe {\n #[cfg(target_arch = \"aarch64\")]\n asm!(\"nop\");\n #[cfg(windows)]\n let x = { asm!(\"nop\") };\n #[cfg(unix)]\n asm!(\"nop\");\n} }"), [("S004", 7)]);
}

#[test]
fn a_written_fold_is_a_blocker_and_a_written_nth_is_not() {
    assert_eq!(blockers("impl Iterator for I {\n fn next(&mut self) -> Option<u8> { None }\n fn nth(&mut self, _: usize) -> Option<u8> { None }\n fn fold<B, F>(self, b: B, _: F) -> B { b }\n}"), [("S014", 4)]);
}

#[test]
fn a_final_method_that_another_one_calls_is_moved() {
    let source = "impl<K: Clone> Clone for S<K> {\n    fn clone(&self) -> Self {\n        let mut new = S::new();\n        new.clone_from(self);\n        new\n    }\n    fn clone_from(&mut self, other: &Self) { self.0 = other.0.clone(); }\n}\n";
    let after = fixed(source);
    assert!(after.contains("new.r2r_clone_from(self);"), "{after}");
    assert!(
        after.contains("impl<K: Clone> S<K>  {\n    fn r2r_clone_from(&mut self, other: &Self)"),
        "{after}"
    );
    assert_eq!(blockers(&after), []);
}

#[test]
fn a_comparison_that_cmp_uses_is_moved() {
    let after = fixed("impl PartialOrd for A {\n    fn partial_cmp(&self, o: &A) -> Option<Ordering> { Some(self.cmp(o)) }\n    fn lt(&self, o: &A) -> bool { !self.ge(o) }\n    fn ge(&self, o: &A) -> bool { self.0 >= o.0 }\n}\nimpl Ord for A {\n    fn cmp(&self, o: &A) -> Ordering { if *self < *o { Less } else { Greater } }\n}\n");
    assert!(after.contains("if self.r2r_lt(o) { Less }"), "{after}");
    assert!(
        after.contains("fn r2r_lt(&self, o: &A) -> bool { !self.r2r_ge(o) }"),
        "{after}"
    );
    assert_eq!(blockers(&after), []);
}

#[test]
fn a_static_mut_becomes_a_cell() {
    let after = fixed("static mut N: u32 = 0;\nfn f() -> u32 { unsafe { N += 1; N } }\n");
    assert!(
        after.contains("static N: R2rn = R2rn(core::cell::UnsafeCell::new(0));"),
        "{after}"
    );
    assert!(
        after.contains("unsafe { (*N.0.get()) += 1; (*N.0.get()) }"),
        "{after}"
    );
    assert_eq!(blockers(&after), []);
}

#[test]
fn code_for_tests_does_not_block() {
    assert_eq!(blockers("#[cfg(test)]\nmod tests { static mut A: u8 = 0; }\n#[test]\nfn t() { static mut B: u8 = 0; }\n#[cfg(not(test))]\nmod m { static mut C: u8 = 0; }"), [("S001", 6)]);
}

#[test]
fn a_constant_computed_from_a_generic_parameter_is_a_blocker() {
    assert_eq!(
        blockers("trait F {\n const A: u32;\n const B: u32 = Self::A - 1;\n}"),
        [("S021", 3)]
    );
    assert_eq!(
        blockers("impl<V: T> One<V> {\n const L: usize = 4 * V::BYTES;\n}"),
        [("S021", 2)]
    );
    // Accepted: a literal, a bound's constant as it is, and an impl with no parameters.
    assert_eq!(blockers("trait F { const A: u32 = 3; } impl<V: T> F for One<V> { const A: u32 = V::A; } impl F for u8 { const A: u32 = 1 + Self::X; }"), []);
}

#[test]
fn a_place_is_read_from_each_refusal_and_not_from_open_goals() {
    let log = "error: `f` has goals that proofs/ doesn't answer\n --> a/src/lib.rs:1:2\n  |\nerror: this has no size\n   --> b/src/lib.rs:30:4\n   |\nnote: in the macro call at b/src/m.rs:7:1\n";
    assert_eq!(
        r2r::cut::places(log),
        [
            ("b/src/lib.rs".to_owned(), 30, 4),
            ("b/src/m.rs".to_owned(), 7, 1)
        ]
    );
}

#[test]
fn a_cut_takes_what_needed_it_along_and_stops_at_what_the_tree_needs() {
    let dir = std::env::temp_dir().join(format!("r2r-cut-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let write = |path: &str, text: &str| {
        let path = dir.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"top\"]\nresolver = \"2\"\nexclude = [\"low\"]\n",
    );
    write("top/Cargo.toml", "[package]\nname = \"top\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nlow = { path = \"../low\" }\n");
    write(
        "top/src/lib.rs",
        "pub fn all() -> u8 { low::needed() + if low::STILL { 1 } else { 0 } }\n",
    );
    write(
        "low/Cargo.toml",
        "[package]\nname = \"low\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        "low/src/lib.rs",
        "mod inner;\npub use inner::{one, two};\npub static STILL: bool = true;\npub fn needed() -> u8 {\n    3\n}\npub fn uses_one() -> u8 {\n    one()\n}\n",
    );
    write(
        "low/src/inner.rs",
        "pub fn one() -> u8 {\n    1\n}\npub fn two() -> u8 {\n    2\n}\n",
    );
    write(
        "log",
        "error: refused\n --> low/src/inner.rs:2:5\nerror: refused\n --> low/src/lib.rs:5:5\n",
    );
    // Two of the crate's five functions would be too much of it, so nothing goes.
    let report = r2r::cut::cut(&dir, &dir.join("log")).unwrap();
    assert!(report.removed.is_empty() && report.kept.len() == 1);
    let low = std::fs::read_to_string(dir.join("low/src/lib.rs")).unwrap();
    assert!(low.contains("uses_one"), "{low}");

    let more: String = (0..80).map(|i| format!("pub fn f{i}() {{}}\n")).collect();
    std::fs::write(dir.join("low/src/lib.rs"), low + &more).unwrap();
    // `needed` is what the root crate calls. Without it going too, the rest gains nothing.
    let report = r2r::cut::cut(&dir, &dir.join("log")).unwrap();
    assert!(report.removed.is_empty(), "{:?}", report.removed);
    assert_eq!(
        report.kept,
        [("low/src/lib.rs:5".to_owned(), "fn needed".to_owned())]
    );

    write("log", "error: refused\n --> low/src/inner.rs:2:5\n");
    let report = r2r::cut::cut(&dir, &dir.join("log")).unwrap();
    let removed: Vec<&str> = report
        .removed
        .iter()
        .map(|(_, what)| what.as_str())
        .collect();
    assert_eq!(removed[0], "fn one");
    assert!(
        removed.contains(&"use one") && removed.contains(&"fn uses_one"),
        "{removed:?}"
    );
    let low = std::fs::read_to_string(dir.join("low/src/lib.rs")).unwrap();
    assert!(low.contains("two") && !low.contains("one"), "{low}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_module_declared_under_a_condition_and_its_opposite_is_read() {
    let dir = std::env::temp_dir().join(format!("r2r-twice-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"t\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[features]\nopen = []\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("src/lib.rs"),
        "#[cfg(feature = \"open\")]\npub mod a;\n#[cfg(not(feature = \"open\"))]\nmod a;\n",
    )
    .unwrap();
    std::fs::write(dir.join("src/a.rs"), "pub union U { a: u8, b: u16 }\n").unwrap();
    let manifest = r2r::manifest::Manifest::load(&dir).unwrap();
    let scan = r2r::scan::scan_crate(&manifest).unwrap();
    assert!(scan.findings.iter().any(|f| f.rule == "S002"));
    let _ = std::fs::remove_dir_all(&dir);
}

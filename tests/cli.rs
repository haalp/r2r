use std::fs;
use std::path::{Path, PathBuf};

use rust2rattle::finding::Severity;
use rust2rattle::manifest::Manifest;
use rust2rattle::port::{self, Options, Root};
use rust2rattle::rules::scan_file;
use rust2rattle::scan::{scan_crate, Scan};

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
fn a_macro_under_a_cfg_is_a_review_and_not_a_blocker() {
    let scan = scan_file(
        "src/lib.rs",
        "#[cfg(feature = \"serde\")]\n#[derive(Serialize)]\nstruct A;\n#[cfg_attr(feature = \"serde\", derive(Deserialize))]\nstruct B;\n#[derive(Serialize)]\nstruct C;\n",
    );
    let found: Vec<_> = scan
        .pending
        .iter()
        .map(|(_, f)| (f.severity, f.line))
        .collect();
    assert_eq!(
        found,
        [
            (Severity::Review, 2),
            (Severity::Review, 4),
            (Severity::Blocker, 6)
        ]
    );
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
        "mod m {\n    #![cfg(feature = \"x\")]\n    #[potted]\n    pub struct Lemon;\n}\n#[potted]\nstruct Lime;\n",
    );
    let found: Vec<_> = scan
        .pending
        .iter()
        .map(|(_, f)| (f.severity, f.line))
        .collect();
    assert_eq!(found, [(Severity::Review, 3), (Severity::Blocker, 6)]);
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
        r#"# Generated by rust2rattle from Cargo.toml. Edit freely.

load("@rattle//bazel:rules.bzl", "rattle_binary")

rattle_binary(
    name = "word_frequency",
    crate_edition = "2021",
    crate_features = ["extra", "loud"],
    const_eval = True,  # a thread_local! runs the library's const fns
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
    assert!(out.join("rust2rattle.json").is_file());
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

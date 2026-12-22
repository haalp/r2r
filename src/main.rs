use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};

use r2r::manifest::Manifest;
use r2r::port::{self, Options, Root};
use r2r::{cut, fix, report, scan, tree};

#[derive(Parser)]
#[command(
    name = "r2r",
    version,
    about = "Rattle everything which is written with Rust"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Report what stands between a Cargo crate and a Rattle build.
    Scan {
        /// The crate's folder, which holds Cargo.toml.
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Print the report as JSON.
        #[arg(long)]
        json: bool,
        /// Features to turn on, besides the defaults.
        #[arg(long, value_delimiter = ',')]
        features: Vec<String>,
        /// Leave the default features off.
        #[arg(long)]
        no_default_features: bool,
    },
    /// Write a copy of a crate with its blockers fixed where that is safe.
    ///
    /// The crate itself is not touched. Each fix has to pass `cargo check`, and
    /// the crate's own tests have to pass as before. Both run the crate's code.
    Fix {
        /// The crate's folder, which holds Cargo.toml.
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Where to write the fixed copy.
        #[arg(long, short)]
        out: PathBuf,
        /// Features to turn on, besides the defaults.
        #[arg(long, value_delimiter = ',')]
        features: Vec<String>,
        /// Leave the default features off.
        #[arg(long)]
        no_default_features: bool,
        /// Check that the copy compiles, but don't run its tests.
        #[arg(long)]
        no_test: bool,
        /// Also take away what has no equivalent: impls for `Path`, `OsStr`, `CStr` and `dyn`,
        /// `PartialEq<str>`, and unions, which become structs of options.
        #[arg(long)]
        bold: bool,
    },
    /// Fix and lay out a crate with everything that it depends on.
    ///
    /// The result is one folder that both Bazel and Cargo can build. Cargo then
    /// tests the crate against the fixed copies of its dependencies.
    Tree {
        /// The crate's folder, which holds Cargo.toml.
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Where to write the crates.
        #[arg(long, short)]
        out: PathBuf,
        /// Path to the rattle/ folder of your checkout of anthropics/rattle.
        #[arg(long, default_value = "../rattle/rattle")]
        rattle: String,
        /// Features to turn on, besides the defaults.
        #[arg(long, value_delimiter = ',')]
        features: Vec<String>,
        /// Leave the default features off.
        #[arg(long)]
        no_default_features: bool,
        /// Don't run any tests.
        #[arg(long)]
        no_test: bool,
        /// Also take away what has no equivalent: impls for `Path`, `OsStr`, `CStr` and `dyn`,
        /// `PartialEq<str>`, and unions, which become structs of options.
        #[arg(long)]
        bold: bool,
    },
    /// Take out of a tree what Rattle refused when it built it.
    ///
    /// Reads the output of `bazel build` on a folder that `tree` wrote, and removes
    /// the function, impl or macro call around each error, wherever Cargo can do without it.
    Cut {
        /// The folder that `tree` wrote.
        tree: PathBuf,
        /// What `bazel build -k` printed.
        #[arg(long)]
        log: PathBuf,
    },
    /// Lay a Cargo crate out as a Rattle crate with its Bazel files.
    Port {
        /// The crate's folder, which holds Cargo.toml.
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Where to write the Rattle crate.
        #[arg(long, short)]
        out: PathBuf,
        /// Path to the rattle/ folder of your checkout of anthropics/rattle.
        #[arg(long, default_value = "../rattle/rattle")]
        rattle: String,
        /// Which root to port, when the crate has both.
        #[arg(long, value_enum)]
        root: Option<RootArg>,
        /// The edition, when Cargo.toml inherits it from a workspace.
        #[arg(long)]
        edition: Option<String>,
        /// Features to turn on, besides the defaults.
        #[arg(long, value_delimiter = ',')]
        features: Vec<String>,
        /// Leave the default features off.
        #[arg(long)]
        no_default_features: bool,
        /// Port despite blockers, and write into a folder that is not empty.
        #[arg(long)]
        force: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum RootArg {
    Lib,
    Bin,
}

/// 0: done, and the crate is ready. 2: scanned, but blocked. 1: an error.
fn run() -> Result<ExitCode> {
    match Cli::parse().command {
        Command::Scan {
            path,
            json,
            features,
            no_default_features,
        } => {
            let manifest = Manifest::load(&path)?;
            let scan = scan::scan_crate_with(&manifest, &features, !no_default_features)?;
            if json {
                println!("{}", report::json(&scan));
            } else {
                print!("{}", report::human(&scan));
            }
            Ok(if scan.ready {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(2)
            })
        }
        Command::Fix {
            path,
            out,
            features,
            no_default_features,
            no_test,
            bold,
        } => {
            let report = fix::fix(&fix::Options {
                path,
                out,
                features,
                default_features: !no_default_features,
                test: !no_test,
                bold,
                careful: false,
                target: None,
            })?;
            print!("{}", report.human());
            Ok(if report.after.ready && report.tests.is_good() {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(2)
            })
        }
        Command::Tree {
            path,
            out,
            rattle,
            features,
            no_default_features,
            no_test,
            bold,
        } => {
            let report = tree::tree(&tree::Options {
                path,
                out,
                rattle,
                features,
                default_features: !no_default_features,
                test: !no_test,
                bold,
            })?;
            print!("{}", report.human());
            Ok(if report.is_ready() {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(2)
            })
        }
        Command::Cut { tree, log } => {
            let report = cut::cut(&tree, &log)?;
            print!("{}", report.human());
            Ok(ExitCode::SUCCESS)
        }
        Command::Port {
            path,
            out,
            rattle,
            root,
            edition,
            features,
            no_default_features,
            force,
        } => {
            let manifest = Manifest::load(&path)?;
            let scan = scan::scan_crate_with(&manifest, &features, !no_default_features)?;
            let options = Options {
                out,
                rattle,
                root: root.map(|root| match root {
                    RootArg::Lib => Root::Lib,
                    RootArg::Bin => Root::Bin,
                }),
                edition,
                features,
                default_features: !no_default_features,
                force,
                deps: Vec::new(),
                module: true,
            };
            let ported = port::port(&manifest, &scan, &options)?;
            println!(
                "wrote {} source file(s) and a {} named `{}` to {}",
                ported.files,
                ported.rule,
                ported.name,
                ported.out.display()
            );
            if scan.reviews > 0 {
                println!(
                    "{} finding(s) to review are in {}/r2r.json",
                    scan.reviews,
                    ported.out.display()
                );
            }
            println!(
                "next, on x86-64 Linux with Rattle built:\n  cd {} && bazel build //:{}",
                ported.out.display(),
                ported.name
            );
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

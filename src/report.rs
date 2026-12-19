use std::fmt::Write;

use crate::finding::Severity;
use crate::scan::Scan;

/// The report a person reads in a terminal.
pub fn human(scan: &Scan) -> String {
    let mut out = String::new();
    let stats = &scan.stats;
    let _ = writeln!(
        out,
        "{}: {} files, {} lines, {} functions, {} unsafe blocks, {} tests",
        scan.name, stats.files, stats.lines, stats.functions, stats.unsafe_blocks, stats.tests
    );

    for severity in [Severity::Blocker, Severity::Review, Severity::Info] {
        let group: Vec<_> = scan
            .findings
            .iter()
            .filter(|finding| finding.severity == severity)
            .collect();
        if group.is_empty() {
            continue;
        }
        let _ = writeln!(out, "\n{} ({})", severity.label(), group.len());
        for finding in group {
            let place = if finding.line == 0 {
                finding.file.clone()
            } else {
                format!("{}:{}", finding.file, finding.line)
            };
            let _ = writeln!(out, "  {} {}  {}", finding.rule, place, finding.message);
        }
    }

    let _ = writeln!(out);
    if scan.ready {
        let _ = writeln!(
            out,
            "READY: no known blocker found. Run `rust2rattle port` to lay the crate out. Only a Rattle build can confirm it."
        );
    } else {
        let _ = writeln!(
            out,
            "BLOCKED: {} blocker(s) have to go before Rattle will build this crate.",
            scan.blockers
        );
    }
    out
}

pub fn json(scan: &Scan) -> String {
    serde_json::to_string_pretty(scan).expect("a scan is plain data")
}

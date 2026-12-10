//! `packprune check`: analyse a pack as `optimise` would and say what is wrong with it, writing nothing. Exit 1 on
//! findings (missing references, sprites no atlas stitches, unreadable files, anything removable, sprites that lower
//! an atlas's mip level, sounds the client cannot play) or on a budget the pack exceeds.

use camino::Utf8PathBuf;
use packprune_engine::run::{self, Checked, Request, RunError};

use super::guarded;
use super::optimise::{self, Input};
use crate::ExitClass;

/// Findings listed per kind before "and N more".
const LISTED: usize = 20;

#[derive(Debug, clap::Args)]
pub struct Args {
    #[command(flatten)]
    pub input: Input,
}

/// The request `optimise` would build for this pack; the output is never used.
fn request(input: &Input) -> Result<Request, RunError> {
    optimise::request(&optimise::Args {
        input: input.clone(),
        output: Utf8PathBuf::new(),
        passes: None,
        expect_report: None,
    })
}

/// The pack analysed as `optimise` would; an error is printed and mapped to its exit class.
pub(crate) fn analyse(input: &Input) -> Result<Checked, ExitClass> {
    guarded(|| run::check(&request(input)?))
}

pub fn run(args: &Args) -> ExitClass {
    let checked = match analyse(&args.input) {
        Ok(checked) => checked,
        Err(class) => return class,
    };
    print(&checked);
    exit_class(&checked)
}

/// 1: findings or an exceeded budget.
pub(crate) fn exit_class(checked: &Checked) -> ExitClass {
    if checked.has_findings() || !checked.exceeded.is_empty() {
        ExitClass::Findings
    } else {
        ExitClass::Clean
    }
}

fn print(checked: &Checked) {
    for warning in &checked.warnings {
        eprintln!("warning: {warning}");
    }
    let report = &checked.bundle.analysis.report;
    println!("{}", report.headline());
    print_memory(checked);
    let mut kinds: Vec<(&str, Vec<String>)> = vec![
        (
            "missing reference",
            report
                .missing
                .iter()
                .map(|m| format!("`{}` ({}) from `{}`", m.target, m.reason, m.source))
                .collect(),
        ),
        (
            "sprite not stitched",
            report
                .not_stitched
                .iter()
                .map(|n| format!("`{}` (file `{}`) from `{}`", n.sprite, n.file, n.source))
                .collect(),
        ),
        (
            "orphan",
            report
                .orphans
                .iter()
                .map(|f| format!("{} ({}, {} B)", f.path, f.kind, f.bytes))
                .collect(),
        ),
        (
            "dead blockstate",
            report
                .dead_blockstates
                .iter()
                .map(|f| f.path.clone())
                .collect(),
        ),
        (
            "unreadable",
            report
                .invalid
                .iter()
                .map(|i| format!("{}: {}", i.path, i.error))
                .collect(),
        ),
    ];
    for (kind, text) in checked.client_findings() {
        match kinds.iter_mut().find(|(listed, _)| *listed == kind) {
            Some((_, lines)) => lines.push(text),
            None => kinds.push((kind, vec![text])),
        }
    }
    for (kind, lines) in kinds {
        for line in lines.iter().take(LISTED) {
            println!("{kind}: {line}");
        }
        if lines.len() > LISTED {
            println!("{kind}: ... and {} more", lines.len() - LISTED);
        }
    }
    for exceeded in &checked.exceeded {
        println!(
            "budget {} exceeded: {} > {}",
            exceeded.budget, exceeded.measured, exceeded.limit
        );
    }
}

fn print_memory(checked: &Checked) {
    let cost = checked
        .bundle
        .run
        .as_ref()
        .and_then(|run| run.cost.as_ref())
        .and_then(|cost| cost.input.as_ref());
    if let Some(cost) = cost {
        println!(
            "client memory: atlas GPU {:.1} MiB, atlas RAM {:.1} MiB, fonts {:.1} MiB{}",
            cost.atlas_gpu_bytes() as f64 / 1_048_576.0,
            cost.atlas_decoded_bytes() as f64 / 1_048_576.0,
            cost.font_bytes() as f64 / 1_048_576.0,
            if cost.complete() {
                ""
            } else {
                " (a floor: the model leaves parts out)"
            }
        );
    }
}

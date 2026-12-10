//! Print the generated configuration schema, with each pass's and optimiser's options.

use std::io::{self, Write};

use packprune_engine::run::Registry;

use crate::ExitClass;

#[derive(Debug, clap::Args)]
pub struct Args {}

pub fn run(_args: &Args) -> ExitClass {
    match writeln!(
        io::stdout().lock(),
        "{:#}",
        Registry::default().config_schema().as_value()
    ) {
        Ok(()) => ExitClass::Clean,
        Err(error) => {
            eprintln!("packprune schema: {error}");
            ExitClass::Error
        }
    }
}

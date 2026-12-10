//! One module per command: its arguments and its body.

use std::panic::{AssertUnwindSafe, catch_unwind};

use packprune_engine::run::RunError;

use crate::ExitClass;

pub mod check;
pub mod diff;
pub mod optimise;
pub mod report;
pub mod schema;
pub mod self_test;

/// `work` with its error printed as `refused: ...` or `error: ...` and mapped to its exit class; a panic is a bug of
/// the tool, exit 3 (the panic hook printed where).
pub(crate) fn guarded<T>(work: impl FnOnce() -> Result<T, RunError>) -> Result<T, ExitClass> {
    match catch_unwind(AssertUnwindSafe(work)) {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => {
            let class = ExitClass::of(&error);
            let label = if class == ExitClass::Refused {
                "refused"
            } else {
                "error"
            };
            eprintln!("{label}: {error}");
            Err(class)
        }
        Err(_) => Err(ExitClass::Error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guarded_maps_each_outcome_to_its_exit_class() {
        assert_eq!(guarded(|| Ok(7)), Ok(7));
        assert_eq!(
            guarded::<()>(|| Err(RunError::Refused("no".into()))),
            Err(ExitClass::Refused)
        );
        assert_eq!(
            guarded::<()>(|| Err(RunError::SelfCheck(Vec::new()))),
            Err(ExitClass::Error)
        );
        assert_eq!(
            guarded::<()>(|| panic!("a bug of the tool")),
            Err(ExitClass::Error)
        );
    }
}

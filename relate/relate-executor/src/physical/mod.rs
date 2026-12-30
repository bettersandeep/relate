//! Opt-in cached physical execution plan (ADR-0914).

mod compile;
mod exec;
mod plan;
#[cfg(test)]
mod tests;

pub use compile::try_compile_physical;
pub(crate) use exec::{execute_physical_read, PhysicalTerminal};
pub use plan::PhysicalPlan;

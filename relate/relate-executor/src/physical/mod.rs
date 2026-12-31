//! Opt-in cached physical execution plan (ADR-0914).

mod compile;
mod compile_agg;
mod compile_in;
mod compile_ordered;
mod exec;
mod exec_agg;
mod plan;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_agg;
#[cfg(test)]
mod tests_multiseek;
#[cfg(test)]
mod tests_ordered;

pub use compile::try_compile_physical;
pub(crate) use exec::{execute_physical_read, PhysicalTerminal};
pub use plan::PhysicalPlan;

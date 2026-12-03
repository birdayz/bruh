//! Code review in the harness ([RFC 0022]): the `review` script namespace and
//! what `bruh review` runs. The deterministic steps are `bruh_review`'s; this
//! crate starts the reviewer and verifier agents as the calling agent, awaits
//! their answers through the agents' await API, sends an invalid result back
//! once, and runs every other step itself. `docs/specs/review.md` is the spec.
//!
//! [RFC 0022]: ../../docs/rfcs/0022-review-in-the-harness.md

mod env;
mod run;
mod tools;

pub use env::{Env, default_target, parse_target, resources};
pub use run::{
    AGENT_TOOLS, AgentResult, Decided, ExecuteOptions, Executed, Input, PlanRequest, Posted,
    Reviewed, caller_model, execute, plan, post, run_verifier,
};
pub use tools::ReviewTools;

#[cfg(test)]
mod tests;

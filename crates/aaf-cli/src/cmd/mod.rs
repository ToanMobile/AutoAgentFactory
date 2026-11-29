//! One module per subcommand. `init`, `doctor`, `accounts`, `gate`, `approve`
//! belong to the cli lane; `board` and `run` to the factory lane.

pub mod accounts;
pub mod approve;
pub mod board;
pub mod cockpit;
pub mod cockpit_actions;
pub mod completions;
pub mod doctor;
pub mod executors;
pub mod gate;
pub mod gc;
pub mod handover;
pub mod init;
pub mod memory;
pub mod merge;
pub mod notify;
pub mod plan;
pub mod proof;
pub mod report;
pub mod repro;
pub mod run;
pub(crate) mod scope;
pub mod setup;
pub mod skills;
pub mod slot;
pub mod sop;
pub mod status;
pub(crate) mod task_ops;
pub mod telegram;
pub mod ui;
pub mod upgrade;
pub mod watch;

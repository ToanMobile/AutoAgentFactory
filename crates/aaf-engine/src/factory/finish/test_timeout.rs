//! b178: a test command that idled out on a tree that already passed it.
//! Host load (GeelyEx2: loadavg ~27) can stall a suite past its idle
//! timeout on code that is fine; the same tree passing that command before
//! is the host's own evidence. The gate runs once more before the ladder
//! sees it, and a second timeout is a flaky test (T2), not a GateFailed.

use aaf_domain::gate::{CommandResult, Receipt};
use aaf_domain::ports::{KvStore, PortResult};
use serde::{Deserialize, Serialize};

use super::transient::{
    blocked_by_commands_alone, command_starved_for_slot, only_failed_command_reasons,
};

/// The commands whose timeout a pass on the same tree can excuse.
const TEST_COMMANDS: [&str; 2] = ["test_scoped", "test_full"];

/// Commands a task's gate runs saw pass on one tree under one config.
#[derive(Debug, Default, Serialize, Deserialize)]
struct TreePasses {
    tree_fp: String,
    config_hash: String,
    passed: Vec<String>,
    /// How often each passed (same order as `passed`).
    #[serde(default)]
    counts: Vec<u32>,
    /// The one gate retry for a timeout on this tree was spent.
    #[serde(default)]
    timeout_retried: bool,
}

fn key(task_id: &str) -> String {
    format!("gate_tree_passes:{task_id}")
}

fn load(store: &dyn KvStore, task_id: &str) -> PortResult<TreePasses> {
    Ok(store
        .get_meta(&key(task_id))?
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default())
}

fn save(store: &dyn KvStore, task_id: &str, passes: &TreePasses) -> PortResult<()> {
    let raw = serde_json::to_string(passes).unwrap_or_default();
    store.set_meta(&key(task_id), &raw)
}

/// Records the commands `receipt` saw pass, for its tree and config only:
/// a receipt of another tree (or config) starts the record over.
pub(super) fn record_passes(
    store: &dyn KvStore,
    task_id: &str,
    receipt: &Receipt,
) -> PortResult<()> {
    if receipt.tree_fp.is_empty() {
        return Ok(());
    }
    let mut passes = load(store, task_id)?;
    if passes.tree_fp != receipt.tree_fp || passes.config_hash != receipt.config_hash {
        passes = TreePasses {
            tree_fp: receipt.tree_fp.clone(),
            config_hash: receipt.config_hash.clone(),
            ..TreePasses::default()
        };
    } else if !receipt.commands.iter().any(CommandResult::passed) {
        return Ok(());
    }
    passes.counts.resize(passes.passed.len(), 0);
    for cmd in receipt.commands.iter().filter(|c| c.passed()) {
        match passes.passed.iter().position(|n| n == &cmd.name) {
            Some(i) => passes.counts[i] = passes.counts[i].saturating_add(1),
            None => {
                passes.passed.push(cmd.name.clone());
                passes.counts.push(1);
            }
        }
    }
    save(store, task_id, &passes)
}

/// What [`judge`] makes of a receipt.
pub(super) enum TestTimeout {
    /// The first timeout on this tree: run the gate once more.
    Retry,
    /// It timed out again: a flaky test; the earlier passes on this tree.
    Flaky { passes: u32 },
}

/// A `BLOCKED` receipt that failed only because test commands idled out
/// (never a slot wait, never anything else blocking), each of which passed
/// before on this very tree and config. Call [`record_passes`] first.
pub(super) fn judge(
    store: &dyn KvStore,
    task_id: &str,
    receipt: &Receipt,
) -> PortResult<Option<TestTimeout>> {
    if receipt.tree_fp.is_empty() || !blocked_by_commands_alone(receipt) {
        return Ok(None);
    }
    let failed: Vec<&CommandResult> = receipt.commands.iter().filter(|c| !c.passed()).collect();
    if failed.is_empty()
        || !failed.iter().all(|c| {
            c.timed_out && !command_starved_for_slot(c) && TEST_COMMANDS.contains(&c.name.as_str())
        })
        || !only_failed_command_reasons(receipt, &failed)
    {
        return Ok(None);
    }
    let mut passes = load(store, task_id)?;
    if passes.tree_fp != receipt.tree_fp || passes.config_hash != receipt.config_hash {
        return Ok(None);
    }
    let mut fewest = u32::MAX;
    for cmd in &failed {
        let Some(i) = passes.passed.iter().position(|n| n == &cmd.name) else {
            return Ok(None);
        };
        fewest = fewest.min(passes.counts.get(i).copied().unwrap_or(1).max(1));
    }
    if passes.timeout_retried {
        return Ok(Some(TestTimeout::Flaky { passes: fewest }));
    }
    passes.timeout_retried = true;
    save(store, task_id, &passes)?;
    Ok(Some(TestTimeout::Retry))
}

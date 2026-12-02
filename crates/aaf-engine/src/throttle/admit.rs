//! Admission: the wait for a slot, then for a calm machine.

use std::io;
use std::path::Path;

use aaf_domain::ports::Clock;

use super::heavy::HeavyTool;
use super::paths::is_guest;
use super::queue::{self, WaitTicket};
use super::slots::{self, Admission, Busy, DrainGuard, MachineView};
use super::{Admitted, Backoff, Budget, FRONT_OF_QUEUE_CAP, Pressure, Progress, Throttle, stats};

/// Floor for host `--estimate-mb` cold-start reservations (2 GiB) so a tiny
/// hint can never bypass shared memory headroom checks.
pub const MIN_ESTIMATE_RSS_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Ceiling for host `--estimate-mb` (64 GiB); larger or overflowing values fall
/// back to exclusive (`Unmeasured`) admission instead of wrapping/stalling.
pub const MAX_ESTIMATE_RSS_BYTES: u64 = 64 * 1024 * 1024 * 1024;

fn resolve_admission_peak(
    data_dir: &Path,
    ask: &Ask<'_>,
    label: &str,
    estimate_rss_bytes: Option<u64>,
) -> Option<u64> {
    let recorded = stats::recorded_peak_for(data_dir, ask.repo_id, label, ask.tool, ask.cmd_family);
    // Sandboxed guests must never self-declare memory size to bypass Unmeasured.
    if is_guest(data_dir) {
        return recorded;
    }
    let Some(raw) = estimate_rss_bytes.filter(|&bytes| bytes > 0) else {
        return recorded;
    };
    if raw > MAX_ESTIMATE_RSS_BYTES {
        return None;
    }
    let clamped = raw.max(MIN_ESTIMATE_RSS_BYTES);
    // An estimate may only raise a reservation, never shrink a measured peak.
    Some(recorded.map_or(clamped, |peak| peak.max(clamped)))
}

/// A waiting command reports at most this often while nothing changes.
pub(super) const PROGRESS_EVERY_SECS: i64 = 10;

/// A command that runs alone starts draining the slots once it has waited
/// this long (see [`slots::try_drain`]).
///
/// ponytail: fixed at one minute; make it a `[machine]` setting when a
/// machine with many slots shows that measured commands wait too long
/// behind a loner, or a loner too long behind them.
pub const DRAIN_AFTER_SECS: u64 = 60;
/// Maximum continuous duration a waiting unmeasured command holds `drain.lock`
/// before temporarily releasing it so measured jobs are not starved behind a
/// long-running blocker.
pub const DRAIN_MAX_HOLD_SECS: u64 = 180;

/// Who asks for a slot.
#[derive(Debug, Clone, Copy)]
pub struct Ask<'a> {
    /// Identifies the repository in `heavy_stats.json`.
    pub repo_id: &'a str,
    pub label: &'a str,
    /// Build tool class (used as a fallback measurement key across labels).
    pub tool: Option<HeavyTool>,
    /// Command family for stats fallback (`@cmd:<family>`) when `tool` is `None`.
    pub cmd_family: Option<&'a str>,
    /// Runs alone whatever was measured of it.
    pub exclusive: bool,
    /// Longest admission wait; `None` waits as long as it takes.
    pub wait_limit_secs: Option<u64>,
}

/// Emits a wait report when its kind changes, else at most every
/// [`PROGRESS_EVERY_SECS`].
struct Reporter {
    last_kind: Option<u8>,
    last_at: i64,
}

fn waited_from(since: i64, now: i64) -> u64 {
    u64::try_from(now - since).unwrap_or(0)
}

impl Throttle<'_> {
    fn report(&self, reporter: &mut Reporter, now: i64, event: &Progress<'_>) {
        let kind = match event {
            Progress::WaitingForSlot { .. } => 0u8,
            Progress::WaitingForMemory { .. } => 1,
            _ => 2,
        };
        if reporter.last_kind != Some(kind) || now - reporter.last_at >= PROGRESS_EVERY_SECS {
            reporter.last_kind = Some(kind);
            reporter.last_at = now;
            (self.progress)(event);
        }
    }

    /// Waits for calm memory and CPU load, then for a slot (measured
    /// commands queue first come, first served through a `WaitTicket`), then
    /// re-checks memory pressure. Waiting for a slot or for memory has no
    /// ceiling (every holder is bounded by its own command timeout); waiting
    /// for CPU load ends after `heavy_wait_secs` with `degraded` set.
    pub fn admit(
        &self,
        data_dir: &Path,
        clock: &dyn Clock,
        repo_id: &str,
        label: &str,
    ) -> io::Result<Admitted> {
        let ask = Ask {
            repo_id,
            label,
            tool: None,
            cmd_family: None,
            exclusive: false,
            wait_limit_secs: None,
        };
        // Without a limit the wait only ends with a slot.
        self.admit_ask(data_dir, clock, &ask)?
            .ok_or_else(|| io::Error::other("admission ended without a slot"))
    }

    /// [`Throttle::admit`] for any kind of command. `None` when
    /// `wait_limit_secs` passed first; nothing is held then.
    pub fn admit_ask(
        &self,
        data_dir: &Path,
        clock: &dyn Clock,
        ask: &Ask<'_>,
    ) -> io::Result<Option<Admitted>> {
        let mut budget = Budget::new(ask.wait_limit_secs, clock.now());
        self.admit_ask_within(data_dir, clock, ask, &mut budget)
    }

    /// [`Throttle::admit_ask`] spending `budget` (its limit, not
    /// `ask.wait_limit_secs`), which an earlier wait may have spent from.
    pub(super) fn admit_ask_within(
        &self,
        data_dir: &Path,
        clock: &dyn Clock,
        ask: &Ask<'_>,
        budget: &mut Budget,
    ) -> io::Result<Option<Admitted>> {
        self.admit_ask_within_estimate(data_dir, clock, ask, budget, None)
    }

    /// Like [`Throttle::admit_ask_within`], using `estimate_rss_bytes` as a
    /// cold-start peak RSS seed when no prior measurement exists yet.
    pub(super) fn admit_ask_within_estimate(
        &self,
        data_dir: &Path,
        clock: &dyn Clock,
        ask: &Ask<'_>,
        budget: &mut Budget,
        estimate_rss_bytes: Option<u64>,
    ) -> io::Result<Option<Admitted>> {
        let label = ask.label;
        let started = clock.now();
        let waited = |now: i64| waited_from(started, now);
        let mut reporter = Reporter {
            last_kind: None,
            last_at: started,
        };
        let mut free_unreadable = false;
        let mut load_wait_started: Option<i64> = None;
        let mut warn_wait_started: Option<i64> = None;
        let mut orphan_tracker = slots::OrphanTracker::new();
        let mut warned = (false, false);
        // A second the clock turned while nothing slept is not a wait.
        let mut ever_waited = false;

        // Wait for a calm machine BEFORE locking any heavy slot to eliminate
        // hold-and-wait starvation when memory pressure is Warn/Critical or
        // CPU load is elevated, then acquire the slot and re-verify once.
        loop {
            // Phase A: wait for calm memory pressure and CPU load without holding a slot.
            let mut calm_backoff = Backoff::new(self.jitter_seed);
            let mut degraded = false;
            loop {
                let now = clock.now();
                let pressure = self.probe.pressure();
                if pressure.is_none() && !warned.0 {
                    warned.0 = true;
                    (self.progress)(&Progress::ProbeUnreadable {
                        what: "memory pressure",
                    });
                }
                let event = match pressure {
                    Some(Pressure::Critical) => Progress::WaitingForMemory {
                        label,
                        pressure: Pressure::Critical,
                        waited_secs: waited(now),
                    },
                    Some(Pressure::Warn) => {
                        let since = *warn_wait_started.get_or_insert(now);
                        if waited_from(since, now) >= self.machine.heavy_wait_secs {
                            degraded = true;
                            break;
                        }
                        Progress::WaitingForMemory {
                            label,
                            pressure: Pressure::Warn,
                            waited_secs: waited(now),
                        }
                    }
                    Some(Pressure::Normal) | None => {
                        warn_wait_started = None;
                        let max = self.machine.max_load_percent;
                        if max == 0 {
                            break;
                        }
                        let load = self.probe.load_percent();
                        if load.is_none() && !warned.1 {
                            warned.1 = true;
                            (self.progress)(&Progress::ProbeUnreadable { what: "CPU load" });
                        }
                        let Some(load) = load.filter(|load| *load > max) else {
                            break;
                        };
                        // Two-stage lazy check: on macOS, `vm.loadavg` counts I/O-waiting
                        // threads and can exceed `max_load_percent` while real CPU is idle.
                        // Verify real CPU busy% only when loadavg exceeds the ceiling.
                        let max_cpu = self.machine.max_cpu_percent;
                        let cpu_busy = if max_cpu > 0 {
                            self.probe.cpu_busy_percent()
                        } else {
                            None
                        };
                        if let Some(busy) = cpu_busy
                            && busy < max_cpu
                        {
                            break;
                        }
                        let since = *load_wait_started.get_or_insert(now);
                        if waited_from(since, now) >= self.machine.heavy_wait_secs {
                            degraded = true;
                            break;
                        }
                        Progress::WaitingForLoad {
                            label,
                            load_percent: load,
                            max_load_percent: max,
                            cpu_busy_percent: cpu_busy,
                            max_cpu_percent: cpu_busy.map(|_| max_cpu),
                            waited_secs: waited(now),
                            gives_up_after_secs: self.machine.heavy_wait_secs,
                        }
                    }
                };
                if budget.parent_exited() || budget.expired(now) {
                    return Ok(None);
                }
                ever_waited = true;
                self.report(&mut reporter, now, &event);
                budget.sleep(self.sleeper, calm_backoff.next_delay());
            }

            // Phase B: acquire a heavy slot.
            let mut slot_backoff = Backoff::new(self.jitter_seed);
            let mut drain: Option<DrainGuard> = None;
            let mut drain_held_since: Option<i64> = None;
            let mut drain_cooldown_until: Option<i64> = None;
            let mut empty_drain_polls: u8 = 0;
            let mut ticket: Option<WaitTicket> = None;
            let mut slot_waited = false;
            let slot = loop {
                // Read again on every attempt: a sibling task of the same repo
                // may record the first measurement while this one waits.
                let peak = resolve_admission_peak(data_dir, ask, label, estimate_rss_bytes);
                let admission = match peak {
                    Some(peak_rss_bytes) if !ask.exclusive => {
                        Admission::Measured { peak_rss_bytes }
                    }
                    _ => Admission::Unmeasured,
                };
                if admission != Admission::Unmeasured {
                    // Measured in the meantime: it no longer needs the machine
                    // to itself, and would shut itself out.
                    drain = None;
                    drain_held_since = None;
                    drain_cooldown_until = None;
                    empty_drain_polls = 0;
                } else {
                    // Unmeasured / exclusive commands use `drain.lock` instead of
                    // the measured FIFO ticket queue.
                    ticket = None;
                }
                let ceiling = self.ceiling();
                let read_group = |pgid| self.control.read_group_state(pgid);
                // FIFO fairness for measured commands: if older live waiters are
                // queued ahead and there are not enough free slots for them plus
                // us, take our own ticket and yield so newcomers polling at 250 ms
                // never starve long-waiting processes.
                let attempt = if admission != Admission::Unmeasured {
                    let ahead_now = queue::older_waiters_than(data_dir, ticket.as_ref(), started);
                    if ahead_now > 0 && slots::free_slot_count(data_dir, ceiling) <= ahead_now {
                        Ok(Err(Busy::SlotsTaken))
                    } else {
                        let view = MachineView {
                            free_memory: &|| self.probe.free_memory_bytes(),
                            group_rss: &|pgid| {
                                self.control
                                    .tree(pgid, &[])
                                    .map(|sample| sample.rss_bytes)
                                    .or_else(|| self.control.rss_bytes(pgid))
                            },
                            group_state: &|pgid| self.control.group_state(pgid),
                        };
                        slots::try_acquire_reading(data_dir, ceiling, admission, &view, &read_group)
                    }
                } else {
                    let view = MachineView {
                        free_memory: &|| self.probe.free_memory_bytes(),
                        group_rss: &|pgid| {
                            self.control
                                .tree(pgid, &[])
                                .map(|sample| sample.rss_bytes)
                                .or_else(|| self.control.rss_bytes(pgid))
                        },
                        group_state: &|pgid| self.control.group_state(pgid),
                    };
                    slots::try_acquire_reading(data_dir, ceiling, admission, &view, &read_group)
                };
                match attempt? {
                    Ok(slot) => break slot,
                    Err(reason) => {
                        if matches!(reason, Busy::NotEnoughMemory { free: None, .. })
                            && !free_unreadable
                        {
                            free_unreadable = true;
                            (self.progress)(&Progress::ProbeUnreadable {
                                what: "free memory",
                            });
                        }
                        let now = clock.now();
                        if !matches!(reason, Busy::Draining) {
                            // Inspect & reap any unlocked orphaned slot in `0..ceiling`
                            // even when `ceiling > 1` currently surfaces `SlotsTaken` or
                            // `NotEnoughMemory` from another live slot.
                            let reaped = slots::observe_and_reap_orphans(
                                data_dir,
                                ceiling,
                                now,
                                self.machine.heavy_wait_secs,
                                &mut orphan_tracker,
                                &read_group,
                            )
                            .unwrap_or(0);
                            if reaped > 0 {
                                continue;
                            }
                        } else {
                            orphan_tracker.clear();
                        }
                        if budget.parent_exited() || budget.expired(now) {
                            return Ok(None);
                        }
                        if admission != Admission::Unmeasured {
                            match reason {
                                Busy::SlotsTaken | Busy::Draining => {
                                    if ticket.is_none() {
                                        ticket = WaitTicket::join(data_dir, started);
                                    }
                                }
                                // Release ticket while waiting on RAM so a large
                                // job never head-of-line blocks smaller jobs.
                                Busy::NotEnoughMemory { .. } => {
                                    ticket = None;
                                }
                                _ => {}
                            }
                        }
                        if admission == Admission::Unmeasured {
                            if !ask.exclusive
                                && drain.is_some()
                                && drain_held_since.is_some_and(|since| {
                                    waited_from(since, now) >= DRAIN_MAX_HOLD_SECS
                                })
                            {
                                drain = None;
                                drain_held_since = None;
                                empty_drain_polls = 0;
                                drain_cooldown_until =
                                    Some(now.saturating_add(
                                        i64::try_from(DRAIN_AFTER_SECS).unwrap_or(60),
                                    ));
                            }
                            let any_slot_locked =
                                slots::free_slot_count(data_dir, ceiling) < ceiling;
                            if any_slot_locked {
                                empty_drain_polls = 0;
                                let cooldown_ok =
                                    drain_cooldown_until.is_none_or(|until| now >= until);
                                if drain.is_none() && cooldown_ok && waited(now) >= DRAIN_AFTER_SECS
                                {
                                    // Failing to drain only costs fairness: the wait
                                    // goes on as before.
                                    drain = slots::try_drain(data_dir).ok().flatten();
                                    if drain.is_some() {
                                        drain_held_since = Some(now);
                                        drain_cooldown_until = None;
                                    }
                                }
                            } else if drain.is_some() {
                                // No live slot is flock-held while we still failed to
                                // acquire alone. Keep `drain` for one fast retry in
                                // case a live holder just exited, then release it so
                                // a sandboxed guest stuck on an unreadable orphan lock
                                // cannot block host processes from reaping it.
                                empty_drain_polls = empty_drain_polls.saturating_add(1);
                                if empty_drain_polls >= 2 {
                                    drain = None;
                                    drain_held_since = None;
                                    empty_drain_polls = 0;
                                }
                            }
                        }
                        let event = Progress::WaitingForSlot {
                            label,
                            reason,
                            waited_secs: waited(now),
                        };
                        self.report(&mut reporter, now, &event);
                        slot_waited = true;
                        ever_waited = true;
                        // A measured waiter queued for a slot polls like the
                        // head of the queue: one deep in an 8 s sleep when it
                        // reached the front left a freed slot idle that long.
                        let fast_wakeup = (admission != Admission::Unmeasured
                            && matches!(reason, Busy::SlotsTaken | Busy::Draining))
                            || drain.is_some();
                        let delay = if fast_wakeup {
                            slot_backoff.next_delay_capped(FRONT_OF_QUEUE_CAP)
                        } else {
                            slot_backoff.next_delay()
                        };
                        budget.sleep(self.sleeper, delay);
                    }
                }
            };
            // It holds the slot(s) now; the queue behind it moves again.
            drop(ticket);
            drop(drain);

            // Phase C: re-check memory pressure right after acquiring the slot
            // if we actually waited in Phase B. If pressure spiked while waiting
            // for a slot, drop the slot so we never hold-and-wait on a pressured
            // machine.
            if slot_waited {
                let pressure_now = self.probe.pressure();
                let must_recheck = match pressure_now {
                    Some(Pressure::Critical) => true,
                    Some(Pressure::Warn) => !degraded,
                    Some(Pressure::Normal) | None => false,
                };
                if must_recheck {
                    ever_waited = true;
                    drop(slot);
                    continue;
                }
            }
            let waited_secs = if ever_waited { waited(clock.now()) } else { 0 };
            if ever_waited {
                (self.progress)(&Progress::Admitted {
                    label,
                    slot: slot.index(),
                    waited_secs,
                });
            }
            return Ok(Some(Admitted {
                slot,
                waited_secs,
                degraded,
            }));
        }
    }
}

//! Automatic overload protection: one low-cost monitor per started guest generation that
//! pauses (freezes) the guest when the detector reports an overload.
//!
//! The monitor never kills, signals or resumes anything. Routinely it reads only the
//! guest's own counters (`ContainerHost::overload_sample`) in the blocking pool. It acts only
//! on the exact generation and `init` identity it was started for, under the operation lock
//! of the instance, and pauses through the same checked freeze as a manual freeze: a guest
//! whose processes are not all, and only, inside its instance cgroup is never frozen.

use super::{Inner, Phase, ProcIdentity};
use crate::overload::{Decision, Detector, Sample};
use anyhow::anyhow;
use ferrodroid_core::backend::{ProtectionState, ProtectionStatus};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// Decides from successive samples of one guest. Production uses the overload `Detector`;
/// tests substitute a scripted policy.
pub(super) trait OverloadJudge: Send {
    fn observe(&mut self, now: Instant, sample: Sample) -> Decision;
}

impl OverloadJudge for Detector {
    fn observe(&mut self, now: Instant, sample: Sample) -> Decision {
        Detector::observe(self, now, sample)
    }
}

/// Overload protection state of one generation, kept on its registry entry.
#[derive(Debug, Clone, Default)]
pub(super) struct Protection {
    /// What list and status report: a warning or failed pause until the guest is healthy
    /// again, an automatic pause until an explicit thaw or stop.
    pub(super) status: Option<ProtectionStatus>,
    /// Bumped by every successful thaw. Evidence sampled in an older epoch is discarded.
    pub(super) epoch: u64,
    /// No observation before this instant, so a resumed guest is not paused right away.
    pub(super) quiet_until: Option<Instant>,
}

impl Protection {
    pub(super) fn state(&self) -> Option<ProtectionState> {
        self.status.as_ref().map(|status| status.state)
    }

    /// A successful thaw ends any decision; observation starts afresh after `grace`.
    pub(super) fn resumed(&mut self, grace: Duration) {
        self.status = None;
        self.epoch += 1;
        self.quiet_until = Some(Instant::now() + grace);
    }

    /// A confirmed manual pause replaces a warning or failed pause, and evidence sampled
    /// before it is discarded.
    pub(super) fn paused_manually(&mut self) {
        if self.state() != Some(ProtectionState::Paused) {
            self.status = None;
        }
        self.epoch += 1;
    }

    fn set(&mut self, state: ProtectionState, message: String) {
        self.status = Some(ProtectionStatus { state, message });
    }
}

enum Probe {
    Frozen,
    Sample(anyhow::Result<Sample>),
}

/// Watches one started generation for overload until it leaves `Running` or the backend is
/// dropped. Holds only a weak reference between samples.
pub(super) fn spawn_overload_monitor(
    inner: &Arc<Inner>,
    id: String,
    generation: u64,
    process: ProcIdentity,
    namespace: Option<PathBuf>,
) {
    let weak = Arc::downgrade(inner);
    let interval = inner.timing.overload_monitor;
    let Some(namespace) = namespace else {
        let message = "Overload protection is off for this guest: its PID namespace is unknown, so its tasks cannot be attributed. Watch it and stop it if it misbehaves.";
        inner.update_protection(&id, generation, 0, |p| {
            p.set(ProtectionState::Unavailable, message.into());
        });
        warn!(instance = %id, "{message}");
        return;
    };
    tokio::spawn(async move {
        let mut judge: Option<Box<dyn OverloadJudge>> = None;
        let mut epoch = 0;
        let mut probe_failing = false;
        loop {
            tokio::time::sleep(interval).await;
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let Some((phase, current, protection)) = inner.with_entry(&id, generation, |e| {
                (e.phase, e.resources.process, e.protection.clone())
            }) else {
                return;
            };
            if phase != Phase::Running || current != Some(process) {
                return;
            }
            if protection.epoch != epoch {
                epoch = protection.epoch;
                judge = None;
                probe_failing = false;
            }
            // An automatic pause holds until the user acts; a resumed guest gets a grace.
            if protection.state() == Some(ProtectionState::Paused)
                || protection.quiet_until.is_some_and(|t| Instant::now() < t)
            {
                continue;
            }

            let host = Arc::clone(&inner.host);
            drop(inner);
            let (probe_id, probe_ns) = (id.clone(), namespace.clone());
            let sampled_at = Instant::now();
            let probe = tokio::task::spawn_blocking(move || match host.freezer_active(&probe_id) {
                None => Probe::Sample(Err(anyhow!(
                    "the freezer state of its cgroup cannot be read"
                ))),
                Some(false) => Probe::Sample(host.overload_sample(&probe_id, &probe_ns)),
                Some(_) => Probe::Frozen,
            })
            .await;
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let sample = match probe {
                // Paused or being paused by someone else: never taken over. Samples taken
                // before the pause say nothing about the guest after it, nor does a warning.
                Ok(Probe::Frozen) => {
                    judge = None;
                    probe_failing = false;
                    inner.update_protection(&id, generation, epoch, |p| {
                        if matches!(
                            p.state(),
                            Some(ProtectionState::Warning | ProtectionState::Unavailable)
                        ) {
                            p.status = None;
                        }
                    });
                    continue;
                }
                Ok(Probe::Sample(sample)) => sample,
                Err(err) => Err(anyhow!("the sampling task failed: {err}")),
            };
            let sample = match sample {
                Ok(sample) => sample,
                Err(err) => {
                    judge = None;
                    if !probe_failing {
                        probe_failing = true;
                        inner.probe_failed(&id, generation, epoch, &err);
                    }
                    continue;
                }
            };
            if std::mem::take(&mut probe_failing) {
                info!(instance = %id, "overload checks work again");
            }

            let policy = judge.get_or_insert_with(|| inner.host.overload_judge());
            match policy.observe(Instant::now(), sample) {
                Decision::Healthy => inner.overload_healthy(&id, generation, epoch),
                Decision::Warn(reason) => inner.overload_warning(&id, generation, epoch, &reason),
                // A failed pause is not retried until the guest is healthy or thawed.
                Decision::Pause(_) if protection.state() == Some(ProtectionState::PauseFailed) => {}
                Decision::Pause(reason) => {
                    inner
                        .auto_pause(&id, generation, process, epoch, sampled_at, &reason)
                        .await;
                }
            }
        }
    });
}

impl Inner {
    /// Changes the protection state of exactly this running generation, unless a thaw has
    /// started a newer epoch since the evidence was sampled.
    fn update_protection<R>(
        &self,
        id: &str,
        generation: u64,
        epoch: u64,
        f: impl FnOnce(&mut Protection) -> R,
    ) -> Option<R> {
        self.with_entry(id, generation, |e| {
            (e.phase == Phase::Running && e.protection.epoch == epoch).then(|| f(&mut e.protection))
        })
        .flatten()
    }

    fn probe_failed(&self, id: &str, generation: u64, epoch: u64, err: &anyhow::Error) {
        let message = format!(
            "Overload protection cannot check this guest ({err:#}), so it cannot pause it automatically until the check works again."
        );
        warn!(instance = id, "{message}");
        self.update_protection(id, generation, epoch, |p| {
            if matches!(p.state(), None | Some(ProtectionState::Warning)) {
                p.set(ProtectionState::Unavailable, message);
            }
        });
    }

    fn overload_healthy(&self, id: &str, generation: u64, epoch: u64) {
        let cleared = self.update_protection(id, generation, epoch, |p| {
            let clear = matches!(
                p.state(),
                Some(
                    ProtectionState::Unavailable
                        | ProtectionState::Warning
                        | ProtectionState::PauseFailed
                )
            );
            if clear {
                p.status = None;
            }
            clear
        });
        if cleared == Some(true) {
            info!(
                instance = id,
                "overload cleared; the guest is healthy again"
            );
        }
    }

    fn overload_warning(&self, id: &str, generation: u64, epoch: u64, reason: &str) {
        let message = format!(
            "Possible overload: {reason}. The guest keeps running; FerroDroid pauses it automatically only if the overload becomes severe."
        );
        let raised = self.update_protection(id, generation, epoch, |p| match p.state() {
            None | Some(ProtectionState::Unavailable) => {
                p.set(ProtectionState::Warning, message.clone());
                true
            }
            Some(ProtectionState::Warning) => {
                p.set(ProtectionState::Warning, message.clone());
                false
            }
            Some(_) => false,
        });
        if raised == Some(true) {
            warn!(instance = id, "{message}");
        }
    }

    /// Pauses this generation for `reason` if it is still exactly the guest the evidence was
    /// sampled from: same `init`, still running, not paused by anyone, evidence still fresh.
    /// Serialized with every other operation on the instance.
    async fn auto_pause(
        self: &Arc<Self>,
        id: &str,
        generation: u64,
        process: ProcIdentity,
        epoch: u64,
        sampled_at: Instant,
        reason: &str,
    ) {
        let _op = self.lock_op(id).await;
        let namespace = self
            .with_entry(id, generation, |e| {
                let current = e.phase == Phase::Running
                    && e.resources.cgroup
                    && e.resources.process == Some(process)
                    && e.protection.epoch == epoch
                    && e.protection.state() != Some(ProtectionState::Paused);
                current.then(|| e.resources.pid_namespace.clone()).flatten()
            })
            .flatten();
        let Some(namespace) = namespace else {
            return;
        };
        // Evidence from before a slow probe or a long wait for the lock is not acted on.
        if sampled_at.elapsed() > self.timing.overload_monitor * 2 {
            return;
        }
        // Never take over a pause that someone else confirmed, requested or left unclear.
        if !self.host.is_alive(&process) || self.host.freezer_active(id) != Some(false) {
            return;
        }

        let (state, message) = match self.freeze_exact(id, &namespace).await {
            Ok(()) => (
                ProtectionState::Paused,
                format!(
                    "Paused automatically: {reason}. Nothing was stopped or deleted; resume (thaw) the instance when ready, or stop it."
                ),
            ),
            Err(err) => (
                ProtectionState::PauseFailed,
                format!(
                    "Overload detected ({reason}), but the automatic pause failed: {err:#} It is not retried while the overload lasts; stop the instance if it does not recover."
                ),
            ),
        };
        warn!(instance = id, "{message}");
        self.with_entry(id, generation, |e| e.protection.set(state, message));
    }
}

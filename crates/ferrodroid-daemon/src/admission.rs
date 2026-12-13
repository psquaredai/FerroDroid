//! Reserve host headroom while Android boots. This is an admission check, not a
//! memory allocation. The kernel still enforces the per-guest hard limit.
use anyhow::{Context, Result, bail, ensure};
use ferrodroid_core::ResourceLimits;
use ferrodroid_core::protocol::LOW_HOST_MEMORY;
use std::path::Path;

pub(crate) struct HostMemory {
    available_mib: u64,
    reserve_mib: u64,
}

impl HostMemory {
    pub(crate) fn read(proc_root: &Path) -> Result<Self> {
        let info = std::fs::read_to_string(proc_root.join("meminfo"))
            .context("Cannot check available host RAM. Retry when /proc/meminfo is readable.")?;
        Self::parse(&info)
            .context("Cannot verify available host RAM. Check /proc/meminfo and retry.")
    }

    pub(crate) fn parse(info: &str) -> Result<Self> {
        let kib = |key| -> Result<u64> {
            let mut rows = info.lines().filter_map(|line| line.strip_prefix(key));
            let mut fields = rows
                .next()
                .context("missing memory field")?
                .split_whitespace();
            let n = fields.next().context("missing memory value")?.parse()?;
            ensure!(
                fields.next() == Some("kB") && fields.next().is_none() && rows.next().is_none(),
                "invalid or duplicate memory field"
            );
            Ok(n)
        };
        let total = kib("MemTotal:")?;
        let available = kib("MemAvailable:")?;
        ensure!(
            total > 0 && available <= total,
            "inconsistent host memory values"
        );
        Ok(Self {
            available_mib: available / 1024,
            reserve_mib: (total / 1024 / 10).clamp(512, 2048),
        })
    }

    pub(crate) fn check(&self, limits: &ResourceLimits, pending_mib: u64) -> Result<()> {
        let boot = boot_mib(limits);
        let required = self
            .reserve_mib
            .saturating_add(boot)
            .saturating_add(pending_mib);
        if self.available_mib < required {
            bail!(
                "{LOW_HOST_MEMORY} Only {} MiB available. Starting this guest needs {required} MiB including {} MiB for the host, {boot} MiB for this launch and {pending_mib} MiB for recent launches. Wait for other guests to finish booting or free some RAM and retry.",
                self.available_mib,
                self.reserve_mib
            );
        }
        Ok(())
    }
}

/// One Android boot reached about 2 GiB. Never budget more than the configured cap.
pub(crate) fn boot_mib(limits: &ResourceLimits) -> u64 {
    match limits.memory_max_mb {
        0 => 2048,
        cap => cap.min(2048),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budgets_available_memory_instead_of_free_or_swap() {
        let host = HostMemory::parse(
            "MemTotal: 67108864 kB\nMemFree: 1 kB\nMemAvailable: 4194304 kB\nSwapFree: 99999999 kB",
        )
        .unwrap();
        let limits = ResourceLimits::default();
        host.check(&limits, 0).unwrap();
        assert!(host.check(&limits, 1).is_err());
        assert!(host.check(&limits, u64::MAX).is_err());
        let unlimited = ResourceLimits {
            memory_max_mb: 0,
            ..limits.clone()
        };
        assert_eq!(boot_mib(&unlimited), 2048);
        let small = ResourceLimits {
            memory_max_mb: 1024,
            ..limits
        };
        host.check(&small, 1024).unwrap();
    }

    #[test]
    fn rejects_bad_or_missing_memory_inputs() {
        for field in [
            "",
            "MemAvailable: -1 kB",
            "MemAvailable: 1 B",
            "MemAvailable: 5000 kB",
            "MemAvailable: 1 kB\nMemAvailable: 2 kB",
        ] {
            assert!(HostMemory::parse(&format!("MemTotal: 4000 kB\n{field}")).is_err());
        }
    }
}

//! Caller-owned readiness budget shared by same-host OCI start and fork operations.
use anyhow::{Context, ensure};
use fs2::FileExt;
use std::fs::File;
use std::io;
use std::time::{Duration, Instant};

const SETTING: &str = "PVISOR_OCI_START_DEADLINE_NS";
const EXPIRED: &str = "OCI startup deadline expired";

#[derive(Clone, Copy, Default)]
pub(super) struct StartupDeadline(Option<Instant>);

impl StartupDeadline {
    pub(super) fn from_env() -> anyhow::Result<Self> {
        Self::parse(crate::env::unicode(SETTING)?.as_deref())
    }

    pub(super) fn parse(value: Option<&str>) -> anyhow::Result<Self> {
        let Some(value) = value else {
            return Ok(Self::default());
        };
        let end = value
            .parse::<u64>()
            .with_context(|| format!("invalid {SETTING}"))?;
        let now = Instant::now();
        let host = crate::util::host_monotonic_ns().context("reading CLOCK_MONOTONIC")?;
        ensure!(end > host, EXPIRED);
        let end = now
            .checked_add(Duration::from_nanos(end - host))
            .context("OCI startup deadline overflow")?;
        Ok(Self(Some(end)))
    }

    pub(super) fn readiness_end(self, default: Instant) -> Instant {
        self.0.unwrap_or(default)
    }

    pub(super) fn limit(self, maximum: Duration) -> anyhow::Result<Duration> {
        let Some(end) = self.0 else {
            return Ok(maximum);
        };
        let left = end.saturating_duration_since(Instant::now());
        ensure!(!left.is_zero(), EXPIRED);
        Ok(left.min(maximum))
    }

    pub(super) fn check(self) -> anyhow::Result<()> {
        self.limit(Duration::MAX).map(|_| ())
    }

    pub(super) fn lock_exclusive(self, file: &File) -> anyhow::Result<()> {
        if self.0.is_none() {
            return Ok(file.lock_exclusive()?);
        }
        loop {
            self.check()?;
            match file.try_lock_exclusive() {
                Ok(()) => return Ok(()),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(self.limit(Duration::from_millis(20))?);
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_deadline_is_independent_of_readiness_wait_start() {
        let now = Instant::now();
        let old_parent_limit = now - Duration::from_secs(1);
        let new_child_limit = now + Duration::from_secs(30);
        let value = (crate::util::host_monotonic_ns().unwrap() + 60_000_000_000).to_string();
        let budget = StartupDeadline::parse(Some(&value)).unwrap();
        let parent_end = budget.readiness_end(old_parent_limit);
        assert!(parent_end > new_child_limit);
        assert_eq!(budget.readiness_end(new_child_limit), parent_end);
        assert_eq!(
            StartupDeadline::parse(None)
                .unwrap()
                .readiness_end(old_parent_limit),
            old_parent_limit
        );
        assert!(StartupDeadline::parse(Some("0")).is_err());
        assert!(StartupDeadline::parse(Some("60s")).is_err());
    }

    #[test]
    fn admission_times_out_while_another_holder_owns_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("catalog.lock");
        let holder = File::create(&path).unwrap();
        holder.lock_exclusive().unwrap();
        let contender = File::open(path).unwrap();
        let budget = StartupDeadline(Some(Instant::now() + Duration::from_millis(40)));
        assert_eq!(
            budget.lock_exclusive(&contender).unwrap_err().to_string(),
            EXPIRED
        );
        drop(holder);
        assert_eq!(
            budget.lock_exclusive(&contender).unwrap_err().to_string(),
            EXPIRED
        );
        StartupDeadline::default()
            .lock_exclusive(&contender)
            .unwrap();
    }
}

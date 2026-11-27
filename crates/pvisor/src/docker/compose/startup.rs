//! Start independent Compose branches while gated ones wait.
use super::readiness::{Condition, POLL_INTERVAL};
use super::*;
use std::thread;

const MAX_CONCURRENT_STARTS: usize = 4;

impl Project {
    pub(super) fn start_reconciled(
        &self,
        store: &Store,
        instances: Vec<Instance>,
        dependencies: bool,
        deadline: Instant,
    ) -> anyhow::Result<Vec<Instance>> {
        let prerequisites = self.start_prerequisites(&instances, dependencies)?;
        let mut unconfirmed: Vec<_> = prerequisites.iter().map(Vec::as_slice).collect();
        let count = instances.len();
        let mut pending: Vec<_> = instances.into_iter().map(Some).collect();
        let mut started = vec![None; count];

        // The project lease belongs to the enclosing up call. Join admitted
        // starts before releasing it, including when one branch fails.
        thread::scope(|scope| {
            let mut in_flight: Vec<(
                usize,
                thread::ScopedJoinHandle<'_, anyhow::Result<Instance>>,
            )> = Vec::new();
            let mut remaining = count;

            while remaining != 0 {
                while let Some(slot) = in_flight.iter().position(|(_, job)| job.is_finished()) {
                    let (index, job) = in_flight.swap_remove(slot);
                    started[index] = Some(
                        job.join()
                            .map_err(|_| anyhow::anyhow!("Compose start worker panicked"))??,
                    );
                    remaining -= 1;
                }
                for (index, pending) in pending.iter_mut().enumerate() {
                    if in_flight.len() == MAX_CONCURRENT_STARTS {
                        break;
                    }
                    if pending.is_none()
                        || !self.dependencies_ready(
                            store,
                            &mut unconfirmed[index],
                            &started,
                            deadline,
                        )?
                    {
                        continue;
                    }
                    let instance = pending.take().context("missing pending service")?;
                    let service = &instance
                        .compose
                        .as_ref()
                        .context("missing Compose ownership for a reconciled service")?
                        .service;
                    let completed_job = self.is_completion_job(service)
                        && instance.state == "exited"
                        && instance.exit_code == Some(0);

                    if instance.state == "running" || completed_job {
                        started[index] = Some(instance);
                        remaining -= 1;
                    } else {
                        let job = thread::Builder::new()
                            .spawn_scoped(scope, move || store.start_by_id(&instance.id))
                            .context("start Compose service worker")?;
                        in_flight.push((index, job));
                    }
                }
                if remaining != 0 {
                    thread::sleep(POLL_INTERVAL);
                }
            }
            started
                .into_iter()
                .collect::<Option<Vec<_>>>()
                .context("missing started service")
        })
    }

    pub(super) fn start_prerequisites(
        &self,
        instances: &[Instance],
        dependencies: bool,
    ) -> anyhow::Result<Vec<Vec<(usize, Condition)>>> {
        if !dependencies {
            return Ok(vec![Vec::new(); instances.len()]);
        }
        let services = instances
            .iter()
            .enumerate()
            .map(|(index, instance)| {
                let member = instance
                    .compose
                    .as_ref()
                    .context("missing Compose ownership")?;
                Ok((member.service.as_str(), index))
            })
            .collect::<anyhow::Result<BTreeMap<_, _>>>()?;
        instances
            .iter()
            .map(|instance| {
                let service = &instance
                    .compose
                    .as_ref()
                    .context("missing Compose ownership")?
                    .service;
                self.document.services[service]
                    .depends_on
                    .entries()
                    .into_iter()
                    .map(|(name, condition)| {
                        let index = services.get(name.as_str()).with_context(|| {
                            format!("dependency {name} has no unique container")
                        })?;
                        Ok((*index, condition))
                    })
                    .collect()
            })
            .collect()
    }

    pub(super) fn dependencies_ready(
        &self,
        store: &Store,
        prerequisites: &mut &[(usize, Condition)],
        started: &[Option<Instance>],
        deadline: Instant,
    ) -> anyhow::Result<bool> {
        if !prerequisites
            .iter()
            .all(|(index, _)| started[*index].is_some())
        {
            return Ok(false);
        }
        while let Some(((index, condition), remaining)) = prerequisites.split_first() {
            let instance = started[*index]
                .as_ref()
                .context("missing started dependency")?;
            // Started only orders launch, including a process that exited
            // immediately. Health and completion require current evidence.
            if *condition != Condition::Started
                && !self.condition_ready(store, instance, *condition, deadline)?
            {
                return Ok(false);
            }
            *prerequisites = remaining;
        }
        Ok(true)
    }
}

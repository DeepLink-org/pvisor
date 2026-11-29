//! Admission-first replacement of project services; never infer ownership by name.
use super::super::PreparedCreate;
use super::*;

struct Plan {
    service: String,
    hash: String,
    previous: Option<Instance>,
    image: Image,
    replace: bool,
    healthcheck: Option<health::Healthcheck>,
}

enum PreparedMember {
    Existing(Instance),
    New(PreparedCreate),
}

impl Project {
    pub(super) fn config_hash(&self, service: &str) -> anyhow::Result<String> {
        let mut definition = self.document.services[service].clone();
        // A build definition is an image producer, not a runtime configuration.
        definition.build = None;
        let volumes: BTreeMap<_, _> = definition
            .volumes
            .iter()
            .filter_map(|mount| {
                let key = mount.split(':').next().unwrap();
                (!key.starts_with('/')).then(|| (key, self.volume_name(key)))
            })
            .collect();
        let bytes = if volumes.is_empty() {
            serde_json::to_vec(&definition)?
        } else {
            serde_json::to_vec(&(&definition, volumes))?
        };
        Ok(blake3::hash(&bytes).to_hex().to_string())
    }

    pub(super) fn cleanup_pending(
        &self,
        store: &Store,
        remove_volumes: bool,
    ) -> anyhow::Result<()> {
        Self::cleanup_pending_named(store, &self.name, remove_volumes)
    }

    pub(super) fn cleanup_pending_named(
        store: &Store,
        name: &str,
        remove_volumes: bool,
    ) -> anyhow::Result<()> {
        for instance in store.instances(true)? {
            if instance
                .compose
                .as_ref()
                .is_some_and(|member| member.project == name && member.replaces.is_some())
            {
                // Anonymous volumes inherited from the old member remain referenced.
                store.remove_pending_recorded(&instance.id, remove_volumes)?;
            }
        }
        Ok(())
    }

    fn recover_and_list(&self, store: &Store) -> anyhow::Result<Vec<Instance>> {
        let snapshot = store.instances(true)?;
        let mut changed = false;
        for candidate in &snapshot {
            if let Some(member) = &candidate.compose
                && member.project == self.name
                && let Some(previous) = &member.replaces
            {
                changed = true;
                if !snapshot.iter().any(|old| &old.id == previous) {
                    ensure!(
                        self.document.services.contains_key(&member.service),
                        "interrupted replacement is now an orphan; inspect it or use compose down"
                    );
                    self.promote(store, &candidate.id, previous, &member.service)?;
                }
            }
        }
        // The caller holds the project lease. Without a pending member there is
        // nothing to recover, and this is already the current planning snapshot.
        if changed {
            self.cleanup_pending(store, false)?;
            store.instances(true)
        } else {
            Ok(snapshot)
        }
    }

    pub(super) fn reconcile(
        &self,
        store: &Store,
        services: &[String],
        options: &UpOptions,
        progress: &mut dyn FnMut(PullProgress),
    ) -> anyhow::Result<Vec<Instance>> {
        let existing = self.recover_and_list(store)?;
        let order = self.order(services, options.dependencies)?;
        let mut plans = vec![];
        // Reject name/ownership/platform conflicts before builds or volume creation.
        for name in &order {
            let definition = &self.document.services[name];
            if let Some(platform) = &definition.platform {
                require_native_platform(platform)?;
            }
            let members: Vec<_> = existing
                .iter()
                .filter(|instance| {
                    instance.compose.as_ref().is_some_and(|member| {
                        member.project == self.name
                            && member.service == *name
                            && member.replaces.is_none()
                    })
                })
                .collect();
            ensure!(
                members.len() <= 1,
                "multiple containers recorded for service {name}"
            );
            let previous = members.first().map(|instance| (*instance).clone());
            ensure!(
                !existing.iter().any(|instance| Some(&instance.name)
                    == definition.container_name.as_ref()
                    && previous.as_ref().is_none_or(|old| old.id != instance.id)),
                "container name is already in use for service {name}"
            );
            plans.push((name.clone(), previous));
        }
        let mut resolved = vec![];
        for (service, previous) in plans {
            let image = if matches!(options.recreate, RecreatePolicy::Never)
                && !matches!(options.build, BuildPolicy::Always)
                && let Some(previous) = &previous
            {
                previous.image.clone()
            } else {
                self.prepare_image(store, &service, options.build, progress)?
            };
            require_native_platform(&image.platform)?;
            let hash = self.config_hash(&service)?;
            let replace = previous.as_ref().is_some_and(|old| match options.recreate {
                RecreatePolicy::Always => true,
                RecreatePolicy::Never => false,
                RecreatePolicy::Changed => {
                    old.compose.as_ref().unwrap().config_hash != hash
                        || old.image.id != image.id
                        || old.image.platform != image.platform
                }
            });
            let healthcheck = if !replace && let Some(previous) = &previous {
                previous.config.healthcheck.clone()
            } else {
                self.resolve_healthcheck(store, &service, &image)?
            };
            if previous.is_none() || replace {
                self.document.services[&service].argv(&image)?;
            }
            resolved.push(Plan {
                service,
                previous,
                hash,
                image,
                replace,
                healthcheck,
            });
        }
        self.validate_health_dependencies(
            &resolved
                .iter()
                .map(|plan| (plan.service.clone(), plan.healthcheck.is_some()))
                .collect(),
            options.dependencies,
        )?;
        let network_name = format!("{}_default", self.name);
        if let Some(network) = store
            .networks()?
            .into_iter()
            .find(|network| network.name == network_name)
        {
            ensure!(
                network.compose_project.as_deref() == Some(&self.name),
                "default network belongs to another owner"
            );
        } else {
            store.create_project_network(
                NetworkCreate {
                    name: network_name,
                    subnet: None,
                    gateway: None,
                },
                Some(&self.name),
            )?;
        }
        let creating: Vec<_> = resolved
            .iter()
            .filter(|plan| plan.previous.is_none() || plan.replace)
            .map(|plan| plan.service.clone())
            .collect();
        self.ensure_volumes(store, &creating)?;
        let mut prepared = vec![];
        let mut view = super::super::catalog_view::CatalogView::default();
        let mut read_members = || view.members(store);
        // Admit every candidate before stopping any previous service. Failure
        // retains pending members for retry/down; no old workload is removed.
        let mut plans = resolved.into_iter();
        while let Some(first) = plans.next() {
            // Prepare at most two requests outside the lock. Admit them in
            // order so a later error keeps any earlier published Session.
            let pair = [Some(first), plans.next()].map(|plan| {
                plan.map(|plan| {
                    let request = self.prepare_member(store, &plan);
                    (plan, request)
                })
            });
            let mut admission = None;
            for (plan, request) in pair.into_iter().flatten() {
                let instance = match request? {
                    PreparedMember::Existing(instance) => instance,
                    PreparedMember::New(request) => {
                        let guard = match &mut admission {
                            Some(guard) => guard,
                            None => admission.insert(store.begin_creation()?),
                        };
                        guard.admit_reading(request, &mut read_members)?
                    }
                };
                prepared.push((plan, instance));
            }
        }
        let mut ready = vec![];
        for (plan, instance) in prepared {
            if plan.replace {
                let previous = plan.previous.as_ref().unwrap();
                store.stop_recorded(
                    &previous.id,
                    options
                        .timeout
                        .unwrap_or(Duration::from_millis(previous.config.stop_timeout_ms)),
                    None,
                )?;
                ready.push(self.promote(store, &instance.id, &previous.id, &plan.service)?);
            } else {
                ready.push(instance);
            }
        }
        Ok(ready)
    }

    fn prepare_member(&self, store: &Store, plan: &Plan) -> anyhow::Result<PreparedMember> {
        if !plan.replace
            && let Some(previous) = &plan.previous
        {
            return Ok(PreparedMember::Existing(previous.clone()));
        }
        let mut config = self.create_request(&plan.service, store, &plan.image)?;
        config.healthcheck = plan.healthcheck.clone();
        if let Some(previous) = &plan.previous {
            config.name = Some(format!("compose-pending-{}", uuid()));
            for mount in &previous.config.mounts {
                if mount
                    .volume
                    .as_deref()
                    .is_some_and(|name| name.starts_with("anonymous:"))
                    && !config.mounts.iter().any(|new| new.target == mount.target)
                {
                    config.mounts.push(mount.clone());
                }
            }
        }
        let membership = Membership {
            project: self.name.clone(),
            service: plan.service.clone(),
            config_hash: plan.hash.clone(),
            replaces: plan.previous.as_ref().map(|old| old.id.clone()),
        };
        let prepared =
            store.prepare_create(config, Some(membership), |_| Ok(plan.image.clone()))?;
        Ok(PreparedMember::New(prepared))
    }

    fn promote(
        &self,
        store: &Store,
        candidate: &str,
        previous_id: &str,
        service: &str,
    ) -> anyhow::Result<Instance> {
        let _guard = store.lock()?;
        let previous = store.find_id(previous_id)?;
        let mut candidate = store.resolve_id(candidate)?;
        if let Some(previous) = &previous {
            ensure!(
                previous
                    .compose
                    .as_ref()
                    .is_some_and(|member| member.project == self.name
                        && member.service == service
                        && member.replaces.is_none()),
                "replacement source ownership changed"
            );
            ensure!(
                !store.active(previous)? && previous.state != "starting",
                "replacement source lifecycle changed"
            );
        }
        ensure!(
            candidate
                .compose
                .as_ref()
                .is_some_and(|member| member.project == self.name
                    && member.service == service
                    && member.replaces.as_deref() == Some(previous_id)),
            "replacement candidate ownership changed"
        );
        ensure!(
            candidate.state == "created" && !store.active(&candidate)?,
            "replacement lifecycle changed"
        );
        let _stages = previous
            .as_ref()
            .map(|previous| staging::lock_previous(store, previous, true))
            .transpose()?;
        let name = self.document.services[service]
            .container_name
            .as_ref()
            .unwrap();
        let members = store.all_allocation_members()?;
        ensure!(
            !members.iter().any(|instance| instance.id != previous_id
                && instance.id != candidate.id
                && instance.name == *name),
            "replacement name is already in use"
        );
        if previous.is_none() {
            store.finish_replacement_retirement(&self.name, service, previous_id)?;
        }
        // Keep the admitted candidate's IP while assigning final DNS names.
        let mut config = candidate.config.clone();
        config.ipv4_address = config.peers.as_ref().map(|peer| peer.address);
        config.peers = None;
        config.name = Some(name.clone());
        store.assign_network_excluding(
            &mut config,
            name,
            Some(service),
            &[previous_id, &candidate.id],
            &members,
        )?;
        candidate.config = config;
        // Persist the validated pending state first. A crash leaves either the
        // old member intact or a disposable unstarted candidate, never an
        // unvalidated workload. Retry/down cleans it without deleting named data.
        store.save(&candidate)?;
        if let Some(previous) = previous {
            store.remove_instance_files(&previous, false)?;
        }
        candidate.name = name.clone();
        candidate.compose.as_mut().unwrap().replaces = None;
        store.save(&candidate)?;
        Ok(candidate)
    }
}

//! Bounded preparation and publication for explicit Compose registry images.
use super::*;
use std::{sync::mpsc, thread};

struct RegistryRequest {
    reference: String,
    platform: &'static str,
    services: Vec<String>,
}

impl Project {
    fn registry_requests(
        &self,
        plans: &[(String, Option<Instance>)],
        options: &UpOptions,
    ) -> anyhow::Result<Vec<RegistryRequest>> {
        let native = native_platform();
        let mut requests: Vec<RegistryRequest> = Vec::new();
        let mut indices: BTreeMap<_, usize> = BTreeMap::new();
        for (service, previous) in plans {
            if matches!(options.recreate, RecreatePolicy::Never)
                && !matches!(options.build, BuildPolicy::Always)
                && previous.is_some()
            {
                continue;
            }
            let definition = &self.document.services[service];
            // Ordered builds may intentionally publish a tag a later service
            // consumes. Keep those plans on the existing preparation path.
            if definition.build.is_some() || definition.image.is_none() {
                return Ok(Vec::new());
            }
            let reference = self.image_name(service);
            let platform = canonical_platform(definition.platform.as_deref().unwrap_or(&native))?;
            let key = (normalize_reference(&reference), platform);
            if let Some(&index) = indices.get(&key) {
                requests[index].services.push(service.clone());
            } else {
                indices.insert(key, requests.len());
                requests.push(RegistryRequest {
                    reference,
                    platform,
                    services: vec![service.clone()],
                });
            }
        }
        Ok(requests)
    }

    pub(super) fn prepare_registry_images(
        &self,
        store: &Store,
        plans: &[(String, Option<Instance>)],
        options: &UpOptions,
        progress: &mut dyn FnMut(PullProgress),
    ) -> anyhow::Result<BTreeMap<String, Image>> {
        let requests = self.registry_requests(plans, options)?;
        if requests.len() < 2 {
            return Ok(BTreeMap::new());
        }
        let mut missing = Vec::new();
        for request in requests {
            if store.local_image(&request.reference)?.is_none() {
                missing.push(request);
            }
        }
        if missing.len() < 2 {
            return Ok(BTreeMap::new());
        }

        thread::scope(|scope| {
            // The producer holds at most one additional staging lease while
            // the publisher builds and commits the preceding Image Pack.
            let (prepared, publish_queue) = mpsc::sync_channel::<(Vec<String>, PreparedPull)>(0);
            let (updates, progress_queue) = mpsc::sync_channel(64);
            let publisher = thread::Builder::new()
                .spawn_scoped(scope, move || {
                    let mut images = BTreeMap::new();
                    for (services, prepared) in publish_queue {
                        let image = store.publish_pull(prepared)?;
                        for service in services {
                            images.insert(service, image.clone());
                        }
                    }
                    Ok::<_, anyhow::Error>(images)
                })
                .context("start Compose image publisher")?;
            let preparer = thread::Builder::new()
                .spawn_scoped(scope, move || {
                    let open_layer_scope = || -> anyhow::Result<_> {
                        let owner = store.images.staging()?;
                        let blobs = owner.path().join("layer-blobs");
                        std::fs::create_dir(&blobs)?;
                        Ok((owner, crate::image::oci::LayerBlobCache::new(blobs)))
                    };
                    let mut scope = match open_layer_scope() {
                        Ok(scope) => Some(scope),
                        Err(error) if crate::image::oci::storage_pressure(&error) => None,
                        Err(error) => return Err(error),
                    };
                    for RegistryRequest {
                        reference,
                        platform,
                        services,
                    } in missing
                    {
                        let image = store.prepare_pull(
                            &reference,
                            platform,
                            &mut |event| {
                                let _ = updates.send(event);
                            },
                            None,
                            scope.as_mut().map(|(_, cache)| cache),
                        )?;
                        // A failed publisher drops the receiver. Dropping this
                        // prepared value releases its staging and image locks.
                        if prepared.send((services, image)).is_err() {
                            break;
                        }
                    }
                    Ok::<_, anyhow::Error>(())
                })
                .context("start Compose image preparer")?;

            // The existing callback still observes one ordered pull stream.
            for event in progress_queue {
                progress(event);
            }
            let images = publisher
                .join()
                .unwrap_or_else(|_| Err(anyhow::anyhow!("Compose image publisher panicked")));
            let preparation = preparer
                .join()
                .unwrap_or_else(|_| Err(anyhow::anyhow!("Compose image preparer panicked")));
            let images = images?;
            preparation?;
            Ok(images)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_registry_aliases_and_preserves_build_order() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("Dockerfile"), "FROM scratch\n").unwrap();
        let project = super::super::tests::load(
            directory.path(),
            r#"
services:
  first:
    image: registry.test/agent
  alias:
    image: registry.test/agent:latest
  other:
    image: registry.test/worker
  build:
    image: registry.test/task
    build: .
"#,
        )
        .unwrap();
        let options = UpOptions::default();
        let mut plans = vec![
            ("first".into(), None),
            ("other".into(), None),
            ("alias".into(), None),
        ];
        let requests = project.registry_requests(&plans, &options).unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].services, ["first", "alias"]);
        assert_eq!(requests[1].services, ["other"]);
        plans.push(("build".into(), None));
        assert!(
            project
                .registry_requests(&plans, &options)
                .unwrap()
                .is_empty()
        );
    }
}

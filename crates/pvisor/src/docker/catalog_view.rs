//! Reuse allocation fields from validated, unchanged Session bytes in one reconcile.

use super::{AllocationMember, Store};
use std::collections::HashMap;

const MAX_ENTRIES: usize = 2048;
const MAX_RECORD_BYTES: usize = 8 * 1024 * 1024;

#[derive(Default)]
pub(super) struct CatalogView {
    entries: HashMap<String, (Vec<u8>, AllocationMember)>,
    retained_bytes: usize,
}

impl CatalogView {
    pub(super) fn members(&mut self, store: &Store) -> anyhow::Result<Vec<AllocationMember>> {
        store.scan_catalog(|id| self.read_member(store, id))
    }

    fn read_member(&mut self, store: &Store, id: &str) -> anyhow::Result<Option<AllocationMember>> {
        let Some(bytes) = store.read_catalog_record_bytes(id)? else {
            self.forget(id);
            return Ok(None);
        };
        if let Some((previous, member)) = self.entries.get(id)
            && previous.as_slice() == bytes.as_slice()
        {
            return Ok(Some(member.clone()));
        }
        self.forget(id);
        let instance = store.decode_catalog_record(id, &bytes)?;
        // Dynamic owner and receipt state can change independently of the
        // Session bytes. Run its projection and associated checks each time.
        let stable = matches!(instance.state.as_str(), "created" | "exited");
        let member = store
            .project_loaded(Some(instance))?
            .as_ref()
            .map(AllocationMember::from);
        if let Some(member) = &member
            && stable
            && self.entries.len() < MAX_ENTRIES
            && bytes.len() <= MAX_RECORD_BYTES - self.retained_bytes
        {
            self.retained_bytes += bytes.len();
            self.entries.insert(id.to_owned(), (bytes, member.clone()));
        }
        Ok(member)
    }

    fn forget(&mut self, id: &str) {
        if let Some((bytes, _)) = self.entries.remove(id) {
            self.retained_bytes -= bytes.len();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docker::tests::{fixture, request};
    use std::fs;

    #[test]
    fn exact_bytes_keep_the_view_current_across_update_and_removal() {
        let (_root, store, _) = fixture();
        let mut create = request();
        create.name = Some("catalog-original".into());
        let mut instance = store.create(create).unwrap();
        let mut view = CatalogView::default();

        {
            let _guard = store.lock().unwrap();
            assert_eq!(view.members(&store).unwrap()[0].name, "catalog-original");
            assert_eq!(view.members(&store).unwrap()[0].id, instance.id);
            instance.name = "catalog-replacement".into();
            instance.config.name = Some(instance.name.clone());
            store.save(&instance).unwrap();
            assert_eq!(view.members(&store).unwrap()[0].name, "catalog-replacement");

            let record = store
                .directory(&instance.id)
                .join(crate::runtime::session_execution::STATE);
            fs::write(record, b"invalid Session").unwrap();
            assert!(view.members(&store).is_err());
            store.save(&instance).unwrap();
        }

        store.remove(&instance.id, false).unwrap();
        let _guard = store.lock().unwrap();
        assert!(view.members(&store).unwrap().is_empty());
    }
}

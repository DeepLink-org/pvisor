use super::*;

const MANAGED: &str = "workspaces-v1";
const PREFIX: &str = "build-";

pub(super) fn create(store: &Store) -> anyhow::Result<tempfile::TempDir> {
    let builds = store.root.join("builds");
    private_directory(&builds)?;
    let managed = builds.join(MANAGED);
    private_directory(&managed)?;
    Ok(tempfile::Builder::new()
        .prefix(PREFIX)
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(managed)?)
}

// Only new frontends hold the lease while copying the context. Older
// versions can still be using a sibling builds/build-* directory.
pub(super) fn prune(store: &Store, report: &mut PruneReport) -> anyhow::Result<()> {
    let builds = store.root.join("builds");
    let managed = builds.join(MANAGED);
    for path in [&builds, &managed] {
        match fs::symlink_metadata(path) {
            Ok(meta) => verify_private_directory(path, &meta)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        }
    }
    for entry in fs::read_dir(managed)? {
        let entry = entry?;
        if !entry
            .file_name()
            .as_encoded_bytes()
            .starts_with(PREFIX.as_bytes())
        {
            continue;
        }
        let path = entry.path();
        verify_private_directory(&path, &fs::symlink_metadata(&path)?)?;
        // Copied directories can be read-only. Never change file modes:
        // a file may also be linked from a published image or checkpoint.
        crate::image::store::make_tree_removable(&path)?;
        let bytes = cache::tree_size(&path)?;
        fs::remove_dir_all(path)?;
        report.workspaces += 1;
        report.bytes += bytes;
    }
    Ok(())
}

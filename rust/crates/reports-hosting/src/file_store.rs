use std::{
    fs::{self, File, Permissions, TryLockError},
    io::{self, ErrorKind, Read},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use reports_core::BoxFuture;

use crate::{RendererRecord, RendererRecordStore, StoreError, tenant_id};

/// Records as one JSON file per tenant, `<directory>/<tenant>.json`, which the provisioner replaces
/// by renaming a complete file over the old one: a reader opens the old record or the new one,
/// never a partial write.
///
/// Whoever can write to the directory can route a tenant anywhere, so the store refuses a directory
/// that its group or others can write to or that belongs to another user, and a record file that
/// belongs to another user.
#[derive(Debug, Clone)]
pub struct FileRendererRecordStore {
    directory: PathBuf,
}

impl FileRendererRecordStore {
    pub fn new(directory: impl AsRef<Path>) -> Self {
        let directory = directory.as_ref();
        Self {
            directory: std::path::absolute(directory).unwrap_or_else(|_| directory.to_owned()),
        }
    }

    fn read(&self, tenant_id: &str) -> Result<Option<RendererRecord>, StoreError> {
        self.check_directory()?;
        let path = self.directory.join(format!("{tenant_id}.json"));
        let mut file = match File::open(&path) {
            Ok(file) => file,
            Err(error) if is_missing(&error) => return Ok(None),
            Err(error) => return Err(io_error(&path, &error)),
        };
        let metadata = file.metadata().map_err(|error| io_error(&path, &error))?;
        if metadata.is_dir() {
            return Err(StoreError::Unauthorized(format!(
                "Access to the path '{}' is denied.",
                path.display()
            )));
        }
        // .NET opens files with this advisory lock, and its writers hold an exclusive one. File
        // systems without locks are read all the same.
        if let Err(TryLockError::WouldBlock) = file.try_lock_shared() {
            return Err(StoreError::Io(format!(
                "The file '{}' is being used by another process.",
                path.display()
            )));
        }
        // The file opened, not the name: a rename since cannot swap in another file.
        if !is_ours(|| file.set_permissions(only_mode(&metadata.permissions()))) {
            return Err(StoreError::Unauthorized(format!(
                "The renderer record file {} belongs to another user.",
                path.display()
            )));
        }
        let mut json = Vec::new();
        file.read_to_end(&mut json)
            .map_err(|error| io_error(&path, &error))?;
        let json = json.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&json);
        let source = format!("The renderer record file {}", path.display());
        RendererRecord::from_json(json, tenant_id, &source).map(Some)
    }

    /// Refuses a directory another user could write records into; a missing one is fine.
    fn check_directory(&self) -> Result<(), StoreError> {
        let permissions = match fs::metadata(&self.directory) {
            Ok(metadata) => metadata.permissions(),
            Err(error) if is_missing(&error) => return Ok(()),
            Err(error) => return Err(io_error(&self.directory, &error)),
        };
        if permissions.mode() & 0o022 != 0 {
            return Err(StoreError::Unauthorized(format!(
                "The renderer record directory {} is writable by other users; only its owner may write to it (chmod 700).",
                self.directory.display()
            )));
        }
        if !is_ours(|| fs::set_permissions(&self.directory, only_mode(&permissions))) {
            return Err(StoreError::Unauthorized(format!(
                "The renderer record directory {} belongs to another user.",
                self.directory.display()
            )));
        }
        Ok(())
    }
}

impl RendererRecordStore for FileRendererRecordStore {
    fn get<'a>(
        &'a self,
        tenant_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<RendererRecord>, StoreError>> {
        Box::pin(async move {
            if !tenant_id::is_valid(tenant_id) {
                return Err(StoreError::InvalidTenantId);
            }
            let (store, tenant_id) = (self.clone(), tenant_id.to_owned());
            tokio::task::spawn_blocking(move || store.read(&tenant_id))
                .await
                .map_err(|_| StoreError::Io("Reading the record file failed.".into()))?
        })
    }
}

/// Whether a file belongs to the current user (or the user is root): only then may its mode be set,
/// here to what it already is. Comparing owner IDs would refuse files on a read-only mount, which
/// nobody can write to and which therefore pass.
fn is_ours(set_same_mode: impl FnOnce() -> io::Result<()>) -> bool {
    set_same_mode().map_or_else(
        |error| error.kind() != ErrorKind::PermissionDenied,
        |()| true,
    )
}

fn only_mode(permissions: &Permissions) -> Permissions {
    Permissions::from_mode(permissions.mode() & 0o7777)
}

fn is_missing(error: &io::Error) -> bool {
    matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

fn io_error(path: &Path, error: &io::Error) -> StoreError {
    let message = format!("{}: {error}", path.display());
    if error.kind() == ErrorKind::PermissionDenied {
        StoreError::Unauthorized(message)
    } else {
        StoreError::Io(message)
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;
    use crate::record::tests::ACME;

    /// A directory only its owner can use, as the provisioner creates it.
    fn directory() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    async fn get(directory: &Path, tenant: &str) -> Result<Option<RendererRecord>, StoreError> {
        FileRendererRecordStore::new(directory).get(tenant).await
    }

    fn write(directory: &Path, name: &str, json: &str) {
        fs::write(directory.join(name), json).unwrap();
    }

    fn is_root() -> bool {
        use std::os::unix::fs::MetadataExt;
        directory().path().metadata().unwrap().uid() == 0
    }

    #[tokio::test]
    async fn a_record_is_read_from_the_file_named_for_its_tenant() {
        let records = directory();
        write(records.path(), "acme.json", ACME);
        let record = get(records.path(), "acme").await.unwrap().unwrap();
        assert_eq!(record.tenant_id, "acme");
        assert_eq!(record.max_concurrent_requests, Some(2));
        write(records.path(), "acme.json", &format!("\u{feff}{ACME}"));
        assert!(get(records.path(), "acme").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn a_tenant_without_a_file_or_a_store_without_a_directory_has_no_record() {
        let records = directory();
        assert!(get(records.path(), "acme").await.unwrap().is_none());
        let missing = records.path().join("none");
        assert!(get(&missing, "acme").await.unwrap().is_none());
        assert!(!missing.exists());
    }

    #[tokio::test]
    async fn a_reader_sees_the_old_record_or_the_new_one() {
        let records = directory();
        let path = records.path().to_owned();
        let large = ACME.replace("secret", &"k".repeat(1 << 20));
        write(&path, "acme.json", ACME);
        let writer = tokio::task::spawn_blocking(move || {
            for round in 0..40 {
                let json = if round % 2 == 0 { &large } else { ACME };
                write(&path, ".acme.tmp", json);
                fs::rename(path.join(".acme.tmp"), path.join("acme.json")).unwrap();
            }
        });
        let mut reads = 0;
        while !writer.is_finished() || reads == 0 {
            assert!(get(records.path(), "acme").await.unwrap().is_some());
            reads += 1;
        }
        writer.await.unwrap();
    }

    #[tokio::test]
    async fn a_file_that_is_not_the_tenants_record_is_refused() {
        let records = directory();
        write(records.path(), "globex.json", ACME);
        write(records.path(), "broken.json", "{");
        for (tenant, end) in [
            ("globex", "holds the record of another tenant."),
            ("broken", "does not hold a renderer record."),
        ] {
            let error = get(records.path(), tenant).await.unwrap_err();
            assert!(matches!(error, StoreError::InvalidData(_)));
            assert!(error.to_string().ends_with(end), "{error}");
        }
    }

    #[tokio::test]
    async fn a_file_its_writer_still_holds_or_a_directory_is_no_record() {
        let records = directory();
        write(records.path(), "acme.json", ACME);
        let writer = File::open(records.path().join("acme.json")).unwrap();
        writer.lock().unwrap();
        let error = get(records.path(), "acme").await.unwrap_err();
        assert!(matches!(error, StoreError::Io(_)), "{error}");
        writer.unlock().unwrap();
        assert!(get(records.path(), "acme").await.unwrap().is_some());

        fs::create_dir(records.path().join("folder.json")).unwrap();
        let error = get(records.path(), "folder").await.unwrap_err();
        assert!(matches!(error, StoreError::Unauthorized(_)), "{error}");
    }

    #[tokio::test]
    async fn a_directory_others_can_write_to_is_refused() {
        let records = directory();
        write(records.path(), "acme.json", ACME);
        for mode in [0o770, 0o702] {
            fs::set_permissions(records.path(), Permissions::from_mode(mode)).unwrap();
            let error = get(records.path(), "acme").await.unwrap_err();
            assert!(matches!(error, StoreError::Unauthorized(_)));
            assert!(error.to_string().contains("is writable by other users"));
        }
        fs::set_permissions(records.path(), Permissions::from_mode(0o755)).unwrap();
        assert!(get(records.path(), "acme").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn another_users_directory_or_file_is_refused() {
        if is_root() {
            return;
        }
        let error = get(Path::new("/etc"), "acme").await.unwrap_err();
        assert!(error.to_string().ends_with("belongs to another user."));

        let records = directory();
        symlink("/etc/hosts", records.path().join("globex.json")).unwrap();
        let error = get(records.path(), "globex").await.unwrap_err();
        assert!(matches!(error, StoreError::Unauthorized(_)));
        assert!(error.to_string().ends_with("belongs to another user."));
    }

    #[tokio::test]
    async fn an_invalid_tenant_id_is_refused() {
        let records = directory();
        for tenant in ["", "Acme", "../acme", "acme/../../etc", "-acme"] {
            let error = get(records.path(), tenant).await.unwrap_err();
            assert!(matches!(error, StoreError::InvalidTenantId));
        }
    }
}

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
};

use tempfile::TempDir;

/// A shell script standing in for the browser. It records the arguments of every launch, and its
/// body can be replaced while the engine uses it.
pub(crate) struct FakeBrowser {
    directory: TempDir,
}

impl FakeBrowser {
    pub(crate) fn new(body: &str) -> Self {
        let fake = Self {
            directory: tempfile::Builder::new()
                .prefix("rustexp-engine-")
                .tempdir()
                .unwrap(),
        };
        fake.replace(body);
        fake
    }

    pub(crate) fn path(&self) -> PathBuf {
        self.directory().join("fake-browser.sh")
    }

    /// A directory for files the body creates.
    pub(crate) fn directory(&self) -> &Path {
        self.directory.path()
    }

    /// Launches already running keep the old body.
    pub(crate) fn replace(&self, body: &str) {
        let source = self.directory().join("source.sh");
        let new = self.directory().join("new.sh");
        let arguments = self.arguments_file();
        fs::write(
            &source,
            format!(
                "#!/bin/sh\nfor a in \"$@\"; do echo \"$a\" >> '{}'; done\n{body}\n",
                arguments.display()
            ),
        )
        .unwrap();
        // Another process has to write the file that is executed. If this one did, a browser that
        // another test starts at that moment would inherit the open file, and Linux refuses to
        // execute a file that is open for writing.
        let copied = Command::new("cp").args([&source, &new]).status().unwrap();
        assert!(copied.success());
        fs::set_permissions(&new, fs::Permissions::from_mode(0o700)).unwrap();
        fs::rename(new, self.path()).unwrap();
    }

    fn arguments_file(&self) -> PathBuf {
        self.directory().join("arguments.txt")
    }

    /// The profile directory of every launch so far.
    pub(crate) fn profiles(&self) -> Vec<PathBuf> {
        fs::read_to_string(self.arguments_file())
            .unwrap_or_default()
            .lines()
            .filter_map(|line| line.strip_prefix("--user-data-dir="))
            .map(PathBuf::from)
            .collect()
    }
}

use std::{env, path::PathBuf};

use crate::BrowserKind;

/// Where one browser is installed, in order of preference.
struct Locations {
    executables: &'static [&'static str],
    directories: &'static [&'static str],
}

#[cfg(target_os = "macos")]
const fn locations(kind: BrowserKind) -> Locations {
    Locations {
        executables: match kind {
            BrowserKind::Chrome => &[
                "Google Chrome.app/Contents/MacOS/Google Chrome",
                "Chromium.app/Contents/MacOS/Chromium",
            ],
            BrowserKind::Edge => &["Microsoft Edge.app/Contents/MacOS/Microsoft Edge"],
        },
        directories: &["/Applications"],
    }
}

#[cfg(not(target_os = "macos"))]
const fn locations(kind: BrowserKind) -> Locations {
    Locations {
        executables: match kind {
            BrowserKind::Chrome => &["google-chrome", "chrome", "chromium", "chromium-browser"],
            BrowserKind::Edge => &[
                "microsoft-edge-stable",
                "microsoft-edge-beta",
                "microsoft-edge-dev",
            ],
        },
        directories: &[
            "/usr/local/sbin",
            "/usr/local/bin",
            "/usr/sbin",
            "/usr/bin",
            "/sbin",
            "/bin",
            "/opt/microsoft/edge",
        ],
    }
}

/// Searches the current directory, then the platform's install directories.
pub(crate) fn find(kind: BrowserKind) -> Option<PathBuf> {
    let Locations {
        executables,
        directories,
    } = locations(kind);
    let current = env::current_dir().ok();
    let in_current = executables
        .iter()
        .filter_map(|executable| Some(current.as_ref()?.join(executable)));
    let installed = executables.iter().flat_map(|executable| {
        directories
            .iter()
            .map(move |directory| PathBuf::from(directory).join(executable))
    });
    in_current.chain(installed).find(|path| path.is_file())
}

//! Finding adb. A path set in the ADB settings wins, then `TRANSFERD_ADB`, then an adb shipped beside the app, then
//! the Android SDK, `PATH`, and the places package managers put it.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Located {
    pub path: PathBuf,
    /// Where it was found, in words for the user.
    pub source: String,
}

fn exe_name() -> &'static str {
    if cfg!(windows) {
        "adb.exe"
    } else {
        "adb"
    }
}

/// Every place adb might be, best first, with a label. Nothing is checked here.
pub fn candidates(
    configured: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
    exe_dir: Option<&Path>,
) -> Vec<(PathBuf, String)> {
    let name = exe_name();
    let mut out: Vec<(PathBuf, String)> = Vec::new();
    if let Some(p) = configured.filter(|p| !p.trim().is_empty()) {
        out.push((
            PathBuf::from(p.trim()),
            "the path in the ADB settings".into(),
        ));
    }
    if let Some(p) = env("TRANSFERD_ADB").filter(|p| !p.is_empty()) {
        out.push((PathBuf::from(p), "TRANSFERD_ADB".into()));
    }
    if let Some(dir) = exe_dir {
        out.push((dir.join(name), "bundled with the app".into()));
        out.push((
            dir.join("platform-tools").join(name),
            "bundled with the app".into(),
        ));
    }
    for var in ["ANDROID_SDK_ROOT", "ANDROID_HOME"] {
        if let Some(root) = env(var).filter(|p| !p.is_empty()) {
            out.push((
                PathBuf::from(root).join("platform-tools").join(name),
                format!("the Android SDK ({var})"),
            ));
        }
    }
    if let Some(path) = env("PATH") {
        for dir in std::env::split_paths(&path) {
            if !dir.as_os_str().is_empty() {
                out.push((dir.join(name), "PATH".into()));
            }
        }
    }
    if let Some(local) = env("LOCALAPPDATA").filter(|p| !p.is_empty()) {
        let local = PathBuf::from(local);
        out.push((
            local
                .join("Android")
                .join("Sdk")
                .join("platform-tools")
                .join(name),
            "the Android SDK".into(),
        ));
        // winget: Google.PlatformTools_<source>\platform-tools
        if let Ok(entries) =
            std::fs::read_dir(local.join("Microsoft").join("WinGet").join("Packages"))
        {
            for e in entries.flatten() {
                if e.file_name()
                    .to_string_lossy()
                    .starts_with("Google.PlatformTools")
                {
                    out.push((
                        e.path().join("platform-tools").join(name),
                        "winget (Google.PlatformTools)".into(),
                    ));
                }
            }
        }
    }
    if let Some(home) = env("HOME")
        .or_else(|| env("USERPROFILE"))
        .filter(|p| !p.is_empty())
    {
        let home = PathBuf::from(home);
        out.push((
            home.join("Android")
                .join("Sdk")
                .join("platform-tools")
                .join(name),
            "the Android SDK".into(),
        ));
        out.push((
            home.join("Library")
                .join("Android")
                .join("sdk")
                .join("platform-tools")
                .join(name),
            "the Android SDK".into(),
        ));
    }
    if !cfg!(windows) {
        for dir in [
            "/usr/bin",
            "/usr/local/bin",
            "/opt/homebrew/bin",
            "/snap/bin",
        ] {
            out.push((Path::new(dir).join(name), "the system".into()));
        }
    }
    out
}

/// The first candidate that exists.
pub fn locate_with(
    configured: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
    exe_dir: Option<&Path>,
    exists: &dyn Fn(&Path) -> bool,
) -> Option<Located> {
    candidates(configured, env, exe_dir)
        .into_iter()
        .find(|(p, _)| exists(p))
        .map(|(path, source)| Located { path, source })
}

/// Find adb on this machine.
pub fn locate(configured: Option<&str>) -> Option<Located> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    locate_with(
        configured,
        &|k| std::env::var(k).ok(),
        exe_dir.as_deref(),
        &|p| p.is_file(),
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn env(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |k| {
            pairs
                .iter()
                .find(|(key, _)| *key == k)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    fn a_configured_path_beats_everything() {
        let e = env(&[("TRANSFERD_ADB", "/x/adb"), ("ANDROID_HOME", "/sdk")]);
        let hit = locate_with(Some("/mine/adb"), &e, None, &|_| true).unwrap();
        assert_eq!(hit.path, PathBuf::from("/mine/adb"));
        assert_eq!(hit.source, "the path in the ADB settings");
    }

    #[test]
    fn order_is_bundled_then_sdk_then_path() {
        let e = env(&[("ANDROID_HOME", "/sdk"), ("PATH", "/bin")]);
        let c = candidates(None, &e, Some(Path::new("/app")));
        let labels: Vec<&str> = c.iter().map(|(_, l)| l.as_str()).collect();
        let bundled = labels
            .iter()
            .position(|l| *l == "bundled with the app")
            .unwrap();
        let sdk = labels
            .iter()
            .position(|l| l.contains("ANDROID_HOME"))
            .unwrap();
        let path = labels.iter().position(|l| *l == "PATH").unwrap();
        assert!(bundled < sdk && sdk < path);
    }

    #[test]
    fn skips_what_does_not_exist_and_reports_nothing_found() {
        let e = env(&[("PATH", "/bin")]);
        assert!(locate_with(None, &e, None, &|_| false).is_none());
        let only_sdk = |p: &Path| p.starts_with("/sdk");
        let e = env(&[("PATH", "/bin"), ("ANDROID_SDK_ROOT", "/sdk")]);
        let hit = locate_with(None, &e, None, &only_sdk).unwrap();
        assert!(hit.path.starts_with("/sdk"));
    }

    #[test]
    fn a_blank_configured_path_is_ignored() {
        let e = env(&[]);
        assert!(candidates(Some("  "), &e, None)
            .iter()
            .all(|(_, l)| l != "the path in the ADB settings"));
    }
}

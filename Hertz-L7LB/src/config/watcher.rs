//! Watches the configuration file and hands every valid new version to a callback.

use std::ffi::OsString;
use std::path::Path;
use std::path::PathBuf;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use notify::Event;
use notify::EventKind;
use notify::RecommendedWatcher;
use notify::RecursiveMode;
use tracing::error;
use tracing::info;
use tracing::warn;

use crate::config::load_config;
use crate::config::Config;

/// Editors write a file in several steps (truncate, write, rename); events arriving within this
/// window are coalesced into one reload.
const DEBOUNCE: Duration = Duration::from_millis(150);

/// Watches the configuration file for changes.
///
/// The parent directory is watched (so atomic save-by-rename is seen), events are filtered to
/// the config file's name, bursts are debounced, and each new version is parsed and validated
/// before `on_change` sees it. An invalid file is logged and ignored: the running configuration
/// stays in effect. Dropping the watcher stops watching.
pub struct ConfigWatcher {
    _watcher: RecommendedWatcher,
}

impl ConfigWatcher {
    /// Starts watching `config_path`, calling `on_change` with each valid new configuration.
    pub fn new<F>(config_path: PathBuf, on_change: F) -> Result<Self, notify::Error>
    where
        F: Fn(Config) + Send + 'static,
    {
        use notify::Watcher;

        let file_name: OsString = config_path
            .file_name()
            .map(OsString::from)
            .unwrap_or_default();
        let (tx, rx) = mpsc::channel::<()>();
        let mut watcher =
            notify::recommended_watcher(move |result: Result<Event, notify::Error>| {
                match result {
                    Ok(event) => {
                        let relevant =
                            matches!(event.kind, EventKind::Modify(_) | EventKind::Create(_))
                                && event
                                    .paths
                                    .iter()
                                    .any(|p| p.file_name() == Some(file_name.as_os_str()));
                        if relevant {
                            // The receiver only disappears when the process is shutting down.
                            let _ = tx.send(());
                        }
                    }
                    Err(e) => warn!(error = %e, "Config file watch error"),
                }
            })?;
        let watch_dir = config_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        watcher.watch(watch_dir, RecursiveMode::NonRecursive)?;

        let path_for_reload = config_path.clone();
        thread::Builder::new()
            .name("hertz-config-watch".to_string())
            .spawn(move || {
                while rx.recv().is_ok() {
                    // Drain the rest of the burst before reading the file.
                    while rx.recv_timeout(DEBOUNCE).is_ok() {}
                    match load_config(&path_for_reload) {
                        Ok(config) => on_change(config),
                        Err(e) => error!(error = %e, "Ignoring invalid config change; keeping the running configuration"),
                    }
                }
            })
            .map_err(|e| notify::Error::generic(&e.to_string()))?;

        info!(path = %config_path.display(), "Config watcher started");
        Ok(Self { _watcher: watcher })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::time::Instant;

    const CONFIG_V1: &str =
        "[server]\nlisten_addr = \"127.0.0.1:3000\"\n[[routes]]\nname = \"v1\"\n\
                             [[routes.backends]]\naddr = \"127.0.0.1:8081\"\n";
    const CONFIG_V2: &str =
        "[server]\nlisten_addr = \"127.0.0.1:3000\"\n[[routes]]\nname = \"v2\"\n\
                             [[routes.backends]]\naddr = \"127.0.0.1:8082\"\n";

    #[test]
    fn delivers_valid_changes_and_ignores_invalid_ones() {
        let dir = std::env::temp_dir().join(format!("hertz-watch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, CONFIG_V1).unwrap();

        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = Arc::clone(&seen);
        let _watcher = ConfigWatcher::new(path.clone(), move |c| {
            sink.lock()
                .expect("test mutex")
                .push(c.routes[0].name.clone());
        })
        .unwrap();

        std::fs::write(&path, "not toml at all").unwrap();
        thread::sleep(DEBOUNCE * 3);
        std::fs::write(&path, CONFIG_V2).unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && seen.lock().expect("test mutex").is_empty() {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(*seen.lock().expect("test mutex"), vec!["v2".to_string()]);
        std::fs::remove_dir_all(&dir).ok();
    }
}

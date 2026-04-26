use std::path::{Path, PathBuf};
use std::sync::Arc;

use arc_swap::ArcSwap;
use notify::{RecommendedWatcher, RecursiveMode, Watcher, Event, EventKind};
use tracing::{error, info, warn};

use crate::config::{load_config, Config};

/// Watches the configuration file for changes and atomically swaps the config.
///
/// Uses `notify` for filesystem events and `ArcSwap` for lock-free atomic swap.
/// Old connections holding a reference to the previous `Arc<Config>` continue
/// unaffected — only new requests pick up the new config.
pub struct ConfigWatcher {
    _watcher: RecommendedWatcher,
}

impl ConfigWatcher {
    /// Start watching a config file. On any write event, the config is re-parsed
    /// and swapped atomically into `config_holder`.
    pub fn new(
        config_path: PathBuf,
        config_holder: Arc<ArcSwap<Config>>,
    ) -> Result<Self, notify::Error> {
        let path_for_handler = config_path.clone();

        let mut watcher = notify::recommended_watcher(
            move |result: Result<Event, notify::Error>| {
                match result {
                    Ok(event) => {
                        // Only react to modify/write events
                        if matches!(
                            event.kind,
                            EventKind::Modify(_) | EventKind::Create(_)
                        ) {
                            info!("Config file change detected, reloading...");
                            match load_config(&path_for_handler) {
                                Ok(new_config) => {
                                    config_holder.store(Arc::new(new_config));
                                    info!("✅ Configuration hot-reloaded successfully (zero-downtime)");
                                }
                                Err(e) => {
                                    error!(
                                        "❌ Failed to parse updated config, keeping previous config: {}",
                                        e
                                    );
                                }
                            }
                        }
                    }
                    Err(e) => {
                        warn!("File watch error: {:?}", e);
                    }
                }
            },
        )?;

        // Watch the parent directory (some editors do atomic save via rename)
        let watch_path = config_path
            .parent()
            .unwrap_or_else(|| Path::new("."));
        watcher.watch(watch_path, RecursiveMode::NonRecursive)?;

        info!("Config watcher started for {:?}", config_path);

        Ok(Self {
            _watcher: watcher,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Note: This is a timing-sensitive integration test. In CI, increase sleep if flaky.
    // We test the core logic (parse + swap) separately from the filesystem watcher.

    #[test]
    fn test_config_reload_logic() {
        let toml_v1 = r#"
[server]
listen_addr = "0.0.0.0:3000"

[[routes]]
name = "v1"
path_prefix = "/"
strategy = "round_robin"

[[routes.backends]]
addr = "127.0.0.1:8081"
"#;
        let toml_v2 = r#"
[server]
listen_addr = "0.0.0.0:3000"

[[routes]]
name = "v2"
path_prefix = "/"
strategy = "least_conn"

[[routes.backends]]
addr = "127.0.0.1:8081"

[[routes.backends]]
addr = "127.0.0.1:8082"
"#;

        // Simulate: load v1, then swap to v2
        let config_v1: Config = toml::from_str(toml_v1).unwrap();
        let holder = Arc::new(ArcSwap::from_pointee(config_v1));

        assert_eq!(holder.load().routes[0].name, "v1");
        assert_eq!(holder.load().routes[0].backends.len(), 1);

        // Simulate hot-reload
        let config_v2: Config = toml::from_str(toml_v2).unwrap();
        holder.store(Arc::new(config_v2));

        assert_eq!(holder.load().routes[0].name, "v2");
        assert_eq!(holder.load().routes[0].backends.len(), 2);
        assert_eq!(holder.load().routes[0].strategy, "least_conn");
    }
}

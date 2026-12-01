//! Hertz-L7LB binary: `hertz-l7lb [config.toml]`.

use std::path::PathBuf;
use std::process::ExitCode;

// mimalloc: per-thread caches suit the thread-per-core workers and avoid allocator contention.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> ExitCode {
    let config_path = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("config.toml"));
    // A small runtime for the control plane; the data plane runs on its own pinned threads.
    let control_plane = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("hertz-control")
        .enable_all()
        .build()
        .expect("failed to build the control-plane runtime");
    match control_plane.block_on(hertz_l7lb::server::run(config_path)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("hertz-l7lb: {e:#}");
            ExitCode::FAILURE
        }
    }
}

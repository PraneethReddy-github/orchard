use std::os::unix::fs::MetadataExt;
use std::sync::Arc;

use anyhow::Context;
use clap::Parser;
use orchard_core::device::DeviceBus;
use orchard_core::paths::Paths;
use orchard_core::store::Store;
use orchard_service::hub::{Hub, Timing};
use orchard_service::server::{self, InstanceLock};
use orchard_usb::UsbBus;
use tokio::signal::unix::{SignalKind, signal};

/// Background service that owns devices, jobs and saved state.
#[derive(Parser)]
#[command(name = "orchardd", version)]
struct Options {
    /// Use simulated devices described in a JSON file.
    #[cfg(feature = "simulation")]
    #[arg(long, value_name = "FILE")]
    simulate: Option<std::path::PathBuf>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let options = Options::parse();
    tracing_subscriber::fmt()
        .json()
        .with_writer(std::io::stderr)
        // Library internals may print device identifiers, so only Orchard logs by default.
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("ORCHARD_LOG").unwrap_or_else(|_| {
                "off,orchard_core=info,orchard_usb=info,orchard_service=info,orchardd=info".into()
            }),
        )
        .init();

    let paths = Paths::from_env()?;
    paths.create().context("could not create private folders")?;
    let Some(lock) = InstanceLock::acquire(&paths.lock())? else {
        tracing::info!("already running");
        return Ok(());
    };
    let store = Store::open(&paths.database())?;
    let (bus, simulated) = select_bus(&options)?;
    let hub = Hub::new(bus, store, Timing::default(), simulated)?;
    let listener = server::bind(&paths.socket(), &lock)?;
    let owner = std::fs::metadata(&paths.runtime)?.uid();
    tracing::info!(simulated, "service ready");

    let mut terminate = signal(SignalKind::terminate())?;
    tokio::select! {
        () = server::serve(listener, hub.clone(), owner) => {}
        () = hub.run() => {}
        _ = terminate.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
    tracing::info!("service stopping");
    std::fs::remove_file(paths.socket())?;
    Ok(())
}

fn select_bus(options: &Options) -> anyhow::Result<(Arc<dyn DeviceBus>, bool)> {
    #[cfg(feature = "simulation")]
    if let Some(script) = &options.simulate {
        let bus = orchard_service::simulation::SimulatedBus::load(script)?;
        return Ok((Arc::new(bus), true));
    }
    let _ = options;
    Ok((Arc::new(UsbBus::from_env()?), false))
}

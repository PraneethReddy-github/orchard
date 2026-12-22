use std::os::unix::fs::MetadataExt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;
use clap::Parser;
use orchard_core::device::DeviceBus;
use orchard_core::paths::Paths;
use orchard_core::store::Store;
use orchard_service::desktop::{Desktop, refresh_session_entry};
use orchard_service::exchange::Exchange;
use orchard_service::explorer::{Explorer, Tools};
use orchard_service::exporter::Exporter;
use orchard_service::gallery::Gallery;
use orchard_service::hub::{Hub, Timing};
use orchard_service::importer::Importer;
use orchard_service::keeper::Keeper;
use orchard_service::pasteboard::Pasteboard;
use orchard_service::server::{self, App, InstanceLock};
use orchard_service::space::Drives;
use orchard_service::wireless::Wireless;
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

/// Longest wait for copies to stop at a safe point.
const FAREWELL: Duration = Duration::from_secs(10);

fn main() -> anyhow::Result<()> {
    let options = Options::parse();
    tracing_subscriber::fmt()
        .json()
        .with_writer(std::io::stderr)
        // Library internals may print device identifiers, so only Orchard logs by default.
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("ORCHARD_LOG").unwrap_or_else(|_| {
                "off,orchard_core=info,orchard_usb=info,orchard_service=info,orchard_gateway=info,orchardd=info".into()
            }),
        )
        .init();

    let paths = Paths::from_env()?;
    paths.create().context("could not create private folders")?;
    let Some(lock) = InstanceLock::acquire(&paths.lock())? else {
        tracing::info!("already running");
        return Ok(());
    };
    let runtime = tokio::runtime::Runtime::new()?;
    let result = runtime.block_on(run(&options, &paths, &lock));
    runtime.shutdown_timeout(FAREWELL);
    // Only now may another service take over the unfinished files.
    drop(lock);
    result
}

async fn run(options: &Options, paths: &Paths, lock: &InstanceLock) -> anyhow::Result<()> {
    let store = Arc::new(Mutex::new(Store::open(&paths.database())?));
    let (bus, simulated) = select_bus(options)?;
    let hub = Hub::new(bus.clone(), store.clone(), Timing::default(), simulated)?;
    let importer = Importer::new(hub.clone(), bus.clone(), store.clone(), paths.scratch())?;
    let gallery = Gallery::new(
        store.clone(),
        importer.clone(),
        paths.pictures(),
        paths.scratch(),
    );
    let open = || {
        let system = orchard_clipboard::System::open()?;
        Ok(Arc::new(system) as Arc<dyn orchard_clipboard::Clipboard>)
    };
    let pasteboard = Pasteboard::new(hub.clone(), store.clone(), paths.clips(), Box::new(open))?;
    let keeper = Keeper::new(hub.clone(), store.clone())?;
    let exporter = Exporter::new(hub.clone(), store.clone());
    let explorer = Explorer::new(
        hub.clone(),
        bus,
        store.clone(),
        gallery.clone(),
        Tools::new(paths.opened(), paths.mounts()),
    );
    let drives = Drives::new(hub.clone(), store.clone());
    let exchange = Exchange::new(
        hub.clone(),
        store.clone(),
        pasteboard.clone(),
        paths.received.clone(),
        paths.outgoing(),
    )?;
    let tailscale = std::env::var_os("ORCHARD_TAILSCALE").unwrap_or_else(|| "tailscale".into());
    let wireless = Wireless::new(
        &hub,
        exchange.clone(),
        paths.certificate(),
        tailscale.into(),
    );
    let app = App {
        drives: drives.clone(),
        hub: hub.clone(),
        importer: importer.clone(),
        gallery,
        pasteboard: pasteboard.clone(),
        keeper: keeper.clone(),
        exporter: exporter.clone(),
        explorer: explorer.clone(),
        exchange,
        retry_wireless: wireless.retry(),
        autostart: paths.autostart.clone(),
    };
    let listener = server::bind(&paths.socket(), lock)?;
    let owner = std::fs::metadata(&paths.runtime)?.uid();
    if let Err(error) = refresh_session_entry(&paths.autostart) {
        tracing::warn!(%error, "the entry that starts this service with the session is out of date");
    }
    tracing::info!(simulated, "service ready");

    let mut terminate = signal(SignalKind::terminate())?;
    tokio::select! {
        () = server::serve(listener, app, owner) => {}
        () = importer.clone().run() => {}
        () = hub.clone().run() => {}
        () = pasteboard.clone().run() => {}
        () = wireless.run() => {}
        () = drives.run() => {}
        () = explorer.clone().run() => {}
        () = Desktop::new(hub.clone(), pasteboard).run() => {}
        _ = terminate.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
    tracing::info!("service stopping");
    importer.stop();
    keeper.stop_all();
    exporter.stop_and_wait();
    explorer.stop();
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

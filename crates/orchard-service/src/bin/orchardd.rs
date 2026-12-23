use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;
use clap::Parser;
use orchard_core::device::DeviceBus;
use orchard_core::paths::Paths;
use orchard_core::store::Store;
use orchard_service::applock::AppLock;
use orchard_service::backups::Backups;
use orchard_service::desktop::{Desktop, refresh_session_entry};
use orchard_service::exchange::Exchange;
use orchard_service::explorer::{Explorer, Tools};
use orchard_service::exporter::Exporter;
use orchard_service::extend::Extend;
use orchard_service::gallery::Gallery;
use orchard_service::hub::{Hub, Timing};
use orchard_service::importer::Importer;
use orchard_service::inspector::Inspector;
use orchard_service::keeper::Keeper;
use orchard_service::menus::show_in_file_managers;
use orchard_service::mirror::Mirror;
use orchard_service::pasteboard::Pasteboard;
use orchard_service::rules::Rules;
use orchard_service::server::{self, App, InstanceLock};
use orchard_service::space::Drives;
use orchard_service::wireless::Wireless;
use orchard_usb::UsbBus;
use tokio::signal::unix::{SignalKind, signal};
use tracing_subscriber::filter::filter_fn;
use tracing_subscriber::prelude::*;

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

/// The device library prints whole messages at its lower levels, and some hold passwords for
/// backups or pairing keys. No setting may turn that on.
fn may_log(target: &str, level: tracing::Level) -> bool {
    level <= tracing::Level::INFO || target.split("::").next() != Some("idevice")
}

fn main() -> anyhow::Result<()> {
    let options = Options::parse();
    // Library internals may print device identifiers, so only Orchard logs by default.
    let wanted = tracing_subscriber::EnvFilter::try_from_env("ORCHARD_LOG").unwrap_or_else(|_| {
        "off,orchard_core=info,orchard_usb=info,orchard_service=info,orchard_gateway=info,orchardd=info".into()
    });
    let lines = tracing_subscriber::fmt::layer()
        .json()
        .with_writer(std::io::stderr)
        .with_filter(filter_fn(|about| may_log(about.target(), *about.level())));
    tracing_subscriber::registry()
        .with(wanted)
        .with(lines)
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
    let backups = Backups::new(
        hub.clone(),
        bus.clone(),
        store.clone(),
        paths.scratch().join("backup"),
    )?;
    let explorer = Explorer::new(
        hub.clone(),
        bus.clone(),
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
    let rules = Rules::new(
        hub.clone(),
        store.clone(),
        importer.clone(),
        keeper.clone(),
        gallery.clone(),
        exporter.clone(),
        backups.clone(),
        Duration::from_secs(5),
    )?;
    let extend = Extend::new(
        hub.clone(),
        store.clone(),
        rules.clone(),
        paths.data.clone(),
    )?;
    let mirror = select_receiver(&hub, &store, paths)?;
    let app = App {
        extend: extend.clone(),
        rules: rules.clone(),
        backups: backups.clone(),
        drives: drives.clone(),
        hub: hub.clone(),
        importer: importer.clone(),
        gallery,
        pasteboard: pasteboard.clone(),
        keeper: keeper.clone(),
        exporter: exporter.clone(),
        explorer: explorer.clone(),
        exchange,
        mirror: mirror.clone(),
        retry_wireless: wireless.retry(),
        lock: AppLock::new(store.clone()),
        inspector: Inspector::new(hub.clone(), bus.clone()),
        autostart: paths.autostart.clone(),
        units: paths.units.clone(),
        shared: paths.shared.clone(),
    };
    let listener = server::bind(&paths.socket(), lock)?;
    let owner = std::fs::metadata(&paths.runtime)?.uid();
    if let Err(error) = refresh_session_entry(&paths.autostart) {
        tracing::warn!(%error, "the entry that starts this service with the session is out of date");
    }
    // The program may have moved.
    if hub
        .settings()
        .is_ok_and(|settings| settings.desktop.file_managers)
        && let Err(error) = show_in_file_managers(&paths.shared, true)
    {
        tracing::warn!(%error, "the entries in the menus of file managers are out of date");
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
        () = backups.clone().run() => {}
        () = explorer.clone().run() => {}
        () = rules.clone().run() => {}
        () = extend.run() => {}
        () = mirror.run() => {}
        () = orchard_service::away::run(hub.clone()) => {}
        () = Desktop::new(hub.clone(), pasteboard).run() => {}
        _ = terminate.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
    tracing::info!("service stopping");
    rules.stop_all();
    importer.stop();
    keeper.stop_all();
    exporter.stop_and_wait();
    explorer.stop();
    backups.stop_and_wait().await;
    std::fs::remove_file(paths.socket())?;
    Ok(())
}

fn select_receiver(
    hub: &Arc<Hub>,
    store: &Arc<Mutex<Store>>,
    paths: &Paths,
) -> anyhow::Result<Arc<Mirror>> {
    let receiver = std::env::var_os("ORCHARD_UXPLAY").unwrap_or_else(|| "uxplay".into());
    let mut announcer = PathBuf::from("/run/avahi-daemon/socket");
    if cfg!(feature = "simulation")
        && let Some(simulated) = std::env::var_os("ORCHARD_ANNOUNCER")
    {
        announcer = simulated.into();
    }
    let (hub, store) = (hub.clone(), store.clone());
    let folder = paths.data.join("mirror");
    Ok(Mirror::new(hub, store, folder, receiver.into(), announcer)?)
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

#[cfg(test)]
mod tests {
    use super::may_log;
    use tracing::Level;

    #[test]
    fn messages_to_a_device_are_never_logged() {
        assert!(!may_log("idevice", Level::DEBUG));
        assert!(!may_log("idevice::mobilebackup2", Level::TRACE));
        assert!(may_log("idevice", Level::WARN));
        assert!(may_log("orchard_usb::media", Level::DEBUG));
    }
}

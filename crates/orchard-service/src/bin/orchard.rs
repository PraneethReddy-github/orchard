use std::process::ExitCode;

use clap::{Parser, Subcommand};
use orchard_core::device::Trust;
use orchard_core::paths::Paths;
use orchard_core::protocol::{Bus, Reply, Request, Snapshot};
use orchard_service::client::{Client, ClientError};
use serde::Serialize;

/// Import, verify and look after media from iPhone and iPad.
#[derive(Parser)]
#[command(name = "orchard", version)]
struct Options {
    /// Print one JSON document per result.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Check that the service runs and can reach the USB device service.
    Health,
    /// List connected and remembered devices.
    Devices {
        /// Show full device identifiers.
        #[arg(long)]
        reveal: bool,
    },
    /// Ask a connected device to trust this computer. Exits with 2 until it does.
    Trust { udid: String },
    /// Remove this computer's pairing with a device.
    Forget { udid: String },
}

#[tokio::main]
async fn main() -> ExitCode {
    match run(Options::parse()).await {
        Ok(code) => code,
        Err(error) => {
            eprintln!("orchard: {error}");
            ExitCode::from(match error.downcast_ref::<ClientError>() {
                Some(ClientError::NotRunning) => 3,
                _ => 1,
            })
        }
    }
}

async fn run(options: Options) -> anyhow::Result<ExitCode> {
    let mut client = Client::connect(&Paths::from_env()?.socket()).await?;
    let json = options.json;
    match options.command {
        Command::Health => {
            let Reply::Health(health) = client.call(Request::Health).await? else {
                anyhow::bail!("the service sent an unexpected reply");
            };
            let healthy = health.bus == Bus::Online;
            if json {
                print_json(&health)?;
            } else {
                println!("Service    {} running", health.version);
                println!("USB        {}", bus_text(&health.bus));
                println!("Connected  {}", health.connected);
                if health.simulated {
                    println!("Devices are simulated.");
                }
            }
            return Ok(ExitCode::from(if healthy { 0 } else { 2 }));
        }
        Command::Devices { reveal } => {
            let Reply::Snapshot(mut snapshot) = client.call(Request::Snapshot).await? else {
                anyhow::bail!("the service sent an unexpected reply");
            };
            if !reveal {
                conceal(&mut snapshot);
            }
            if json {
                print_json(&snapshot)?;
            } else {
                print_devices(&snapshot);
            }
        }
        Command::Trust { udid } => {
            let Reply::Trust(trust) = client.call(Request::RequestTrust { udid }).await? else {
                anyhow::bail!("the service sent an unexpected reply");
            };
            if json {
                print_json(&serde_json::json!({ "trust": trust }))?;
            } else {
                println!("{}", trust_text(trust));
            }
            return Ok(ExitCode::from(match trust {
                Trust::Trusted => 0,
                _ => 2,
            }));
        }
        Command::Forget { udid } => {
            client.call(Request::Forget { udid }).await?;
            if json {
                print_json(&serde_json::json!({ "forgotten": true }))?;
            } else {
                println!("Forgotten.");
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn print_json(value: &impl Serialize) -> anyhow::Result<()> {
    println!("{}", serde_json::to_string(value)?);
    Ok(())
}

fn conceal(snapshot: &mut Snapshot) {
    use orchard_core::device::{Reading, mask};
    for device in &mut snapshot.connected {
        device.udid = device.masked_id.clone();
        if let Some(facts) = &mut device.facts
            && let Reading::Known(serial) = &mut facts.serial
        {
            *serial = mask(serial);
        }
    }
    for device in &mut snapshot.remembered {
        device.udid = mask(&device.udid);
    }
}

fn bus_text(bus: &Bus) -> String {
    match bus {
        Bus::Starting => "starting".into(),
        Bus::Online => "ready".into(),
        Bus::Offline { reason } => format!("unavailable: {reason}"),
    }
}

fn trust_text(trust: Trust) -> &'static str {
    match trust {
        Trust::Checking => "checking",
        Trust::Untrusted => "not trusted yet",
        Trust::Pending => "waiting: unlock the device and tap Trust",
        Trust::Denied => "trust was declined on the device",
        Trust::Locked => "locked: enter the passcode on the device",
        Trust::Trusted => "ready",
        Trust::Unreachable => "not answering",
    }
}

fn print_devices(snapshot: &Snapshot) {
    if snapshot.bus != Bus::Online {
        println!("USB {}", bus_text(&snapshot.bus));
    }
    if snapshot.connected.is_empty() {
        println!("No device is connected.");
    }
    for device in &snapshot.connected {
        let name = device.facts.as_ref().map_or("Unnamed device", |f| &f.name);
        let state = trust_text(device.trust);
        println!("{name}  {}  {state}", device.udid);
    }
    for device in &snapshot.remembered {
        println!("remembered: {}  {}", device.name, device.udid);
    }
}

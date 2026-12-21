//! Desktop window. All state lives in the service, so closing this loses nothing.

use std::fs::OpenOptions;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use orchard_core::paths::Paths;
use orchard_core::protocol::{ErrorCode, Failure, Reply, Request, Snapshot};
use orchard_service::client::{Client, ClientError};
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_dialog::DialogExt;

const SERVICE_EVENT: &str = "service";
const RETRY: Duration = Duration::from_secs(1);
const RETRY_FAILED: Duration = Duration::from_secs(10);
/// A service that ends sooner than this could not start. Later, it is simply started again.
const EARLY: Duration = Duration::from_secs(5);

#[derive(Clone, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum Service {
    Connecting,
    Connected { snapshot: Snapshot },
    Lost { message: String },
}

struct Latest(Mutex<Service>);

/// Closes the gap between the window loading and its first event.
#[tauri::command]
fn current(latest: State<'_, Latest>) -> Service {
    latest
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

#[tauri::command]
async fn call(paths: State<'_, Paths>, request: Request) -> Result<Reply, Failure> {
    let result = async { Client::connect(&paths.socket()).await?.call(request).await }.await;
    result.map_err(|error| match error {
        ClientError::Refused(failure) => failure,
        other => Failure {
            code: ErrorCode::Internal,
            message: other.to_string(),
        },
    })
}

/// Returns nothing if the person closed the dialog.
#[tauri::command]
async fn choose_folder(window: tauri::Window) -> Result<Option<String>, Failure> {
    let (send, chosen) = tokio::sync::oneshot::channel();
    window
        .dialog()
        .file()
        .set_parent(&window)
        .pick_folder(move |folder| {
            let _ = send.send(folder);
        });
    let failed = |message: String| Failure {
        code: ErrorCode::Internal,
        message,
    };
    let folder = chosen
        .await
        .map_err(|_| failed("The folder dialog could not be opened.".into()))?;
    let Some(folder) = folder else {
        return Ok(None);
    };
    let path = folder.into_path().map_err(|e| failed(e.to_string()))?;
    let path = path
        .into_os_string()
        .into_string()
        .map_err(|_| failed("The name of that folder is not valid text.".into()))?;
    Ok(Some(path))
}

fn publish(app: &AppHandle, service: Service) {
    *app.state::<Latest>()
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = service.clone();
    if let Err(error) = app.emit(SERVICE_EVENT, service) {
        eprintln!("orchard: could not update the window: {error}");
    }
}

async fn follow(app: AppHandle, paths: Paths) {
    let mut started: Option<Started> = None;
    loop {
        let error = match watch(&app, &paths).await {
            Ok(never) => match never {},
            Err(error) => error,
        };
        let mut pause = RETRY;
        let message = match error {
            ClientError::NotRunning => match ensure_started(&mut started, &paths) {
                Ok(()) => None,
                Err(error) => {
                    pause = RETRY_FAILED;
                    Some(error.to_string())
                }
            },
            other => Some(other.to_string()),
        };
        publish(
            &app,
            message.map_or(Service::Connecting, |message| Service::Lost { message }),
        );
        tokio::time::sleep(pause).await;
    }
}

async fn watch(app: &AppHandle, paths: &Paths) -> Result<std::convert::Infallible, ClientError> {
    let mut updates = Client::connect(&paths.socket()).await?.subscribe().await?;
    loop {
        let snapshot = updates.next().await?;
        publish(app, Service::Connected { snapshot });
    }
}

struct Started {
    child: Child,
    at: Instant,
}

/// Starts the service unless the one started earlier is still coming up.
fn ensure_started(started: &mut Option<Started>, paths: &Paths) -> std::io::Result<()> {
    if let Some(Started { child, at }) = started {
        match child.try_wait()? {
            None => return Ok(()),
            Some(status) => {
                let early = at.elapsed() < EARLY;
                *started = None;
                if early && !status.success() {
                    return Err(std::io::Error::other(format!(
                        "It stopped right after starting ({status}). Details are in {}.",
                        paths.log().display()
                    )));
                }
            }
        }
    }
    paths.create()?;
    let log = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(paths.log())?;
    // Its own process group keeps it working after this window closes.
    let child = Command::new(std::env::current_exe()?.with_file_name("orchardd"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log)
        .process_group(0)
        .spawn()?;
    *started = Some(Started {
        child,
        at: Instant::now(),
    });
    Ok(())
}

fn main() {
    let paths = Paths::from_env().unwrap_or_else(|error| {
        eprintln!("orchard: {error}");
        std::process::exit(1);
    });
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _, _| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.unminimize();
                let _ = window.set_focus();
            }
        }))
        .plugin(tauri_plugin_dialog::init())
        .manage(Latest(Mutex::new(Service::Connecting)))
        .manage(paths.clone())
        .invoke_handler(tauri::generate_handler![call, current, choose_folder])
        .setup(move |app| {
            tauri::async_runtime::spawn(follow(app.handle().clone(), paths));
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("the desktop window could not start");
}

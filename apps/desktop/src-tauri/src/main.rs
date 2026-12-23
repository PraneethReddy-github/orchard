//! Desktop window. All state lives in the service, so closing this loses nothing.

use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use orchard_core::explore::FilePlace;
use orchard_core::media::{Format, format, starts_like_media};
use orchard_core::paths::Paths;
use orchard_core::protocol::{ErrorCode, Failure, PictureSize, Reply, Request, Snapshot};
use orchard_core::source::is_safe;
use orchard_service::client::{Client, ClientError, end_older_version};
use serde::Serialize;
use tauri::http::{Response, StatusCode};
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_dialog::DialogExt;
use tokio::sync::Semaphore;

const PAGE_EVENT: &str = "page";
const SERVICE_EVENT: &str = "service";
const RETRY: Duration = Duration::from_secs(1);
const RETRY_FAILED: Duration = Duration::from_secs(10);
/// A service that ends sooner than this could not start. Later, it is simply started again.
const EARLY: Duration = Duration::from_secs(5);

#[derive(Clone, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum Service {
    Connecting,
    Connected { snapshot: Box<Snapshot> },
    Lost { message: String },
}

struct Latest(Mutex<Service>);

/// The page asked for on the command line, until the window has shown it.
struct Wanted(Mutex<Option<String>>);

/// Understands `--page clipboard`.
fn page_in(arguments: &[String]) -> Option<String> {
    let at = arguments.iter().position(|a| a == "--page")?;
    arguments.get(at + 1).cloned()
}

#[tauri::command]
fn wanted_page(wanted: State<'_, Wanted>) -> Option<String> {
    wanted
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
}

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
    let dialog = window.dialog().file().set_parent(&window);
    dialog.pick_folder(move |folder| {
        let _ = send.send(folder);
    });
    let folder = chosen.await.map_err(|_| no_dialog())?;
    folder.map(text_of).transpose()
}

/// Returns nothing if the person closed the dialog.
#[tauri::command]
async fn choose_files(window: tauri::Window, many: bool) -> Result<Option<Vec<String>>, Failure> {
    let (send, chosen) = tokio::sync::oneshot::channel();
    let dialog = window.dialog().file().set_parent(&window);
    if many {
        dialog.pick_files(move |files| {
            let _ = send.send(files);
        });
    } else {
        dialog.pick_file(move |file| {
            let _ = send.send(file.map(|file| vec![file]));
        });
    }
    let files = chosen.await.map_err(|_| no_dialog())?;
    files
        .map(|files| files.into_iter().map(text_of).collect())
        .transpose()
}

fn no_dialog() -> Failure {
    Failure {
        code: ErrorCode::Internal,
        message: "The dialog could not be opened.".into(),
    }
}

fn text_of(path: tauri_plugin_dialog::FilePath) -> Result<String, Failure> {
    let failed = |message: String| Failure {
        code: ErrorCode::Internal,
        message,
    };
    let path = path.into_path().map_err(|e| failed(e.to_string()))?;
    path.into_os_string()
        .into_string()
        .map_err(|_| failed("That name is not valid text.".into()))
}

/// Opens a saved original in its usual program, or shows it in the file manager.
#[tauri::command]
async fn open_saved(
    paths: State<'_, Paths>,
    archive: String,
    path: String,
    reveal: bool,
) -> Result<(), Failure> {
    let failed = |message: &str| Failure {
        code: ErrorCode::BadRequest,
        message: message.into(),
    };
    // Only pictures and videos, because opening other kinds of files could run them.
    if !is_safe(&path) || !matches!(format(&path), Format::Image | Format::Video) {
        return Err(failed("That file cannot be opened from here."));
    }
    let Reply::Snapshot(snapshot) = call(paths, Request::Snapshot).await? else {
        return Err(failed("The service sent an unexpected reply."));
    };
    let folder = snapshot.imports.archives.iter().find(|a| a.id == archive);
    let file = folder
        .map(|a| Path::new(&a.path).join(&path))
        .filter(|file| file.symlink_metadata().is_ok_and(|meta| meta.is_file()))
        .ok_or_else(|| failed("The drive with this file is not connected."))?;
    // Other programs may go by the contents, and those come from the device.
    let mut head = Vec::new();
    let read = std::fs::File::open(&file).and_then(|f| f.take(16).read_to_end(&mut head));
    if !reveal && (read.is_err() || !starts_like_media(&head)) {
        return Err(failed(
            "That file does not contain a picture or video. You can still show it in its folder.",
        ));
    }
    let opened = if reveal {
        tauri_plugin_opener::reveal_item_in_dir(file)
    } else {
        tauri_plugin_opener::open_path(file, None::<&str>)
    };
    opened.map_err(|error| failed(&format!("The file could not be opened: {error}")))
}

/// Opens a file in its usual program, or shows it in the file manager.
#[tauri::command]
async fn open_file(
    paths: State<'_, Paths>,
    place: FilePlace,
    path: String,
    reveal: bool,
) -> Result<(), Failure> {
    let failed = |message: String| Failure {
        code: ErrorCode::BadRequest,
        message,
    };
    let opened = if reveal {
        if place != FilePlace::Computer {
            return Err(failed("That file is not on this computer.".into()));
        }
        tauri_plugin_opener::reveal_item_in_dir(path)
    } else {
        // The service refuses what could run something.
        let Reply::File { path } = call(paths, Request::OpenFile { place, path }).await? else {
            return Err(failed("The service sent an unexpected reply.".into()));
        };
        tauri_plugin_opener::open_path(path, None::<&str>)
    };
    opened.map_err(|error| failed(format!("The file could not be opened: {error}")))
}

/// Opens the page of a link from a phone, after the person was asked about it.
#[tauri::command]
async fn open_note(paths: State<'_, Paths>, id: String) -> Result<(), Failure> {
    let failed = |message: String| Failure {
        code: ErrorCode::BadRequest,
        message,
    };
    // The service only calls something a link if it leads to a web page.
    match call(paths, Request::NoteText { id }).await? {
        Reply::NoteText { text, link: true } => tauri_plugin_opener::open_url(text, None::<&str>)
            .map_err(|error| failed(format!("The page could not be opened: {error}"))),
        _ => Err(failed("This is not a link.".into())),
    }
}

/// Pictures for the window, as `picture://localhost/small?udid=…&key=…`.
struct Pictures(Semaphore);

async fn picture(app: &AppHandle, uri: String) -> Result<Vec<u8>, StatusCode> {
    let url = tauri::Url::parse(&uri).map_err(|_| StatusCode::BAD_REQUEST)?;
    let size = match url.path() {
        "/small" => PictureSize::Small,
        "/large" => PictureSize::Large,
        _ => return Err(StatusCode::NOT_FOUND),
    };
    let value = |name: &str| {
        let mut pairs = url.query_pairs();
        pairs
            .find(|(key, _)| key == name)
            .map(|(_, v)| v.into_owned())
    };
    let (Some(udid), Some(key)) = (value("udid"), value("key")) else {
        return Err(StatusCode::BAD_REQUEST);
    };
    let paths = app.state::<Paths>();
    // The service answers a limited number of clients, and other requests need room too.
    let turns = app.state::<Pictures>();
    let _turn = turns.0.acquire().await.map_err(|_| StatusCode::GONE)?;
    match call(paths.clone(), Request::Picture { udid, key, size }).await {
        Ok(Reply::Picture { path }) if Path::new(&path).starts_with(paths.pictures()) => {
            tokio::fs::read(path)
                .await
                .map_err(|_| StatusCode::NOT_FOUND)
        }
        _ => Err(StatusCode::NOT_FOUND),
    }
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
    if end_older_version(&paths.socket()).await? {
        return Err(ClientError::NotRunning);
    }
    let mut updates = Client::connect(&paths.socket()).await?.subscribe().await?;
    loop {
        let snapshot = updates.next().await?;
        publish(
            app,
            Service::Connected {
                snapshot: Box::new(snapshot),
            },
        );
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

/// An AppImage is one file for three programs, so an argument tells which one is meant.
fn run_part() {
    let mut arguments = std::env::args_os().skip(1);
    let program = match arguments.next().as_ref().and_then(|first| first.to_str()) {
        Some("--service") => "orchardd",
        Some("--command") => "orchard",
        _ => return,
    };
    let own = std::env::current_exe();
    let error = match own {
        Ok(own) => Command::new(own.with_file_name(program))
            .args(arguments)
            .exec(),
        Err(error) => error,
    };
    eprintln!("orchard: {program} could not be started: {error}");
    std::process::exit(1);
}

fn main() {
    run_part();
    let paths = Paths::from_env().unwrap_or_else(|error| {
        eprintln!("orchard: {error}");
        std::process::exit(1);
    });
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, arguments, _| {
            if let Some(page) = page_in(&arguments) {
                let _ = app.emit(PAGE_EVENT, page);
            }
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.unminimize();
                let _ = window.set_focus();
            }
        }))
        .register_asynchronous_uri_scheme_protocol("picture", |context, request, responder| {
            let app = context.app_handle().clone();
            tauri::async_runtime::spawn(async move {
                let mut answer = Response::builder().header("Content-Type", "image/jpeg");
                let body = match picture(&app, request.uri().to_string()).await {
                    Ok(jpeg) => jpeg,
                    Err(status) => {
                        answer = answer.status(status);
                        Vec::new()
                    }
                };
                match answer.body(body) {
                    Ok(answer) => responder.respond(answer),
                    Err(error) => eprintln!("orchard: could not answer with a picture: {error}"),
                }
            });
        })
        .manage(Pictures(Semaphore::new(8)))
        .plugin(tauri_plugin_dialog::init())
        .manage(Latest(Mutex::new(Service::Connecting)))
        .manage(paths.clone())
        .manage(Wanted(Mutex::new(page_in(
            &std::env::args().collect::<Vec<_>>(),
        ))))
        .invoke_handler(tauri::generate_handler![
            call,
            current,
            choose_folder,
            choose_files,
            open_saved,
            open_file,
            open_note,
            wanted_page
        ])
        .setup(move |app| {
            tauri::async_runtime::spawn(follow(app.handle().clone(), paths));
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("the desktop window could not start");
}

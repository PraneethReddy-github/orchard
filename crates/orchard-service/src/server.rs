//! Local socket server. Only processes of the same user are answered.

use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use orchard_core::clips::Hidden;
use orchard_core::device::Link;
use orchard_core::product;
use orchard_core::protocol::{
    Call, ConnectedDevice, ErrorCode, ExportFrom, Failure, MAX_LINE, PROTOCOL, Reply, Request,
    ServerLine,
};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Notify, Semaphore};
use tokio::task::JoinSet;
use tokio_util::codec::{Framed, LinesCodec, LinesCodecError};

use crate::applock::AppLock;
use crate::backups::Backups;
use crate::desktop::start_with_session;
use crate::diagnose::{System, diagnose};
use crate::exchange::Exchange;
use crate::explorer::Explorer;
use crate::exporter::Exporter;
use crate::extend::Extend;
use crate::gallery::Gallery;
use crate::hub::Hub;
use crate::importer::Importer;
use crate::inspector::Inspector;
use crate::keeper::Keeper;
use crate::menus::show_in_file_managers;
use crate::mirror::Mirror;
use crate::pasteboard::Pasteboard;
use crate::rules::Rules;
use crate::space::Drives;
use crate::units;

const MAX_CLIENTS: usize = 32;
const MAX_RUNNING: usize = 8;
const FIRST_MESSAGE: Duration = Duration::from_secs(5);
const WRITE: Duration = Duration::from_secs(10);
const IDLE: Duration = Duration::from_secs(60);

/// Everything a request can reach.
#[derive(Clone)]
pub struct App {
    pub backups: Arc<Backups>,
    pub hub: Arc<Hub>,
    pub drives: Arc<Drives>,
    pub importer: Arc<Importer>,
    pub gallery: Arc<Gallery>,
    pub pasteboard: Arc<Pasteboard>,
    pub keeper: Arc<Keeper>,
    pub exporter: Arc<Exporter>,
    pub explorer: Arc<Explorer>,
    pub exchange: Arc<Exchange>,
    pub mirror: Arc<Mirror>,
    pub rules: Arc<Rules>,
    /// Makes the connection for phones try again.
    pub retry_wireless: Arc<Notify>,
    /// Where the desktop looks for programs to start with the session.
    pub inspector: Arc<Inspector>,
    pub lock: Arc<AppLock>,
    pub extend: Arc<Extend>,
    pub autostart: PathBuf,
    pub units: PathBuf,
    pub shared: PathBuf,
}

/// Held for the life of the service so a second instance cannot start.
pub struct InstanceLock(#[expect(dead_code, reason = "dropping the file releases the lock")] File);

impl InstanceLock {
    /// Returns `None` when another instance already runs.
    pub fn acquire(path: &Path) -> io::Result<Option<Self>> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(path)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self(file))),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }
}

/// The lock proves that any socket already at `path` is left over from a crash.
pub fn bind(path: &Path, _lock: &InstanceLock) -> io::Result<UnixListener> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

pub async fn serve(listener: UnixListener, app: App, owner: u32) {
    let slots = Arc::new(Semaphore::new(MAX_CLIENTS));
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(error) => {
                // Usually too many open files. Existing work must go on meanwhile.
                tracing::error!(%error, "could not accept a connection");
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        if !matches!(stream.peer_cred(), Ok(peer) if peer.uid() == owner) {
            tracing::warn!("refused a connection from another user");
            continue;
        }
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            tracing::warn!("refused a connection because too many clients are connected");
            continue;
        };
        let app = app.clone();
        tokio::spawn(async move {
            if let Err(error) = converse(stream, app).await {
                tracing::debug!(%error, "client connection ended");
            }
            drop(slot);
        });
    }
}

type Lines = Framed<UnixStream, LinesCodec>;

async fn converse(stream: UnixStream, app: App) -> Result<(), LinesCodecError> {
    let mut lines = Framed::new(stream, LinesCodec::new_with_max_length(MAX_LINE));
    let Ok(Some(first)) = tokio::time::timeout(FIRST_MESSAGE, lines.next()).await else {
        return Ok(());
    };
    if !greet(&mut lines, &first?).await? {
        return Ok(());
    }

    let mut updates = app.hub.subscribe();
    let mut subscribed = false;
    // Slow requests run beside the loop, so they never hold back updates.
    let mut running = JoinSet::new();
    loop {
        tokio::select! {
            line = lines.next(), if running.len() < MAX_RUNNING => {
                let Some(line) = line else { return Ok(()) };
                match serde_json::from_str::<Call>(&line?) {
                    Ok(Call { id, request: Request::Subscribe }) => {
                        subscribed = true;
                        updates.mark_changed();
                        send(&mut lines, &ServerLine::Ok { id, reply: Reply::Done }).await?;
                    }
                    Ok(call) => {
                        let app = app.clone();
                        // Its own task finishes what it started even if the client leaves.
                        let work = tokio::spawn(async move { handle(&app, call.request).await });
                        running.spawn(async move {
                            match work.await.unwrap_or_else(|error| Err(stopped(&error))) {
                                Ok(reply) => ServerLine::Ok { id: call.id, reply },
                                Err(error) => ServerLine::Error { id: call.id, error },
                            }
                        });
                    }
                    Err(error) => send(&mut lines, &bad_request(&error)).await?,
                }
            }
            Some(finished) = running.join_next() => {
                if let Ok(line) = finished {
                    send(&mut lines, &line).await?;
                }
            }
            changed = updates.changed(), if subscribed => {
                if changed.is_err() {
                    return Ok(());
                }
                let snapshot = updates.borrow_and_update().clone();
                send(&mut lines, &ServerLine::Event { snapshot: Box::new(snapshot) }).await?;
            }
            // Subscribers may stay silent. Anyone else would only occupy a place.
            () = tokio::time::sleep(IDLE), if !subscribed && running.is_empty() => return Ok(()),
        }
    }
}

fn stopped(error: &tokio::task::JoinError) -> Failure {
    tracing::error!(%error, "a request failed");
    Failure {
        code: ErrorCode::Internal,
        message: "Something went wrong inside the service. Try again.".into(),
    }
}

async fn greet(lines: &mut Lines, first: &str) -> Result<bool, LinesCodecError> {
    let (accepted, line) = match serde_json::from_str::<Call>(first) {
        Ok(Call {
            id,
            request: Request::Hello { protocol: PROTOCOL },
        }) => (
            true,
            ServerLine::Ok {
                id,
                reply: Reply::Hello {
                    protocol: PROTOCOL,
                    version: product::VERSION.into(),
                },
            },
        ),
        Ok(call) => (
            false,
            ServerLine::Error {
                id: call.id,
                error: Failure {
                    code: ErrorCode::IncompatibleProtocol,
                    message: format!(
                        "This service speaks protocol {PROTOCOL}. Restart {} so every part runs the same version.",
                        product::NAME
                    ),
                },
            },
        ),
        Err(error) => (false, bad_request(&error)),
    };
    send(lines, &line).await?;
    Ok(accepted)
}

/// Uses id 0, which clients never send, because the real id could not be read.
fn bad_request(error: &serde_json::Error) -> ServerLine {
    ServerLine::Error {
        id: 0,
        error: Failure {
            code: ErrorCode::BadRequest,
            message: format!("The request is not valid: {error}."),
        },
    }
}

async fn send(lines: &mut Lines, line: &ServerLine) -> Result<(), LinesCodecError> {
    let text = serde_json::to_string(line).map_err(io::Error::from)?;
    // A client that stops reading must not keep its place forever.
    tokio::time::timeout(WRITE, lines.send(text))
        .await
        .unwrap_or_else(|_| Err(io::Error::from(io::ErrorKind::TimedOut).into()))
}

async fn handle(app: &App, request: Request) -> Result<Reply, Failure> {
    let App {
        hub,
        importer,
        gallery,
        ..
    } = app;
    match request {
        Request::Health => Ok(Reply::Health(hub.health())),
        Request::Snapshot => Ok(Reply::Snapshot(Box::new(hub.snapshot()))),
        Request::Refresh => {
            hub.refresh();
            Ok(Reply::Done)
        }
        Request::RequestTrust { udid } => hub.request_trust(&udid).await.map(Reply::Trust),
        Request::Forget { udid } => {
            let forgotten = hub.forget(&udid).await;
            // Declined while the device is there, so it stays in the list with its work.
            let stays = hub.snapshot().remembered.iter().any(|d| d.udid == udid);
            if !stays {
                let (importer, gallery) = (importer.clone(), gallery.clone());
                let backups = app.backups.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    importer.forget(&udid);
                    gallery.forget(&udid);
                    backups.forget(&udid);
                })
                .await;
            }
            forgotten.map(|()| Reply::Done)
        }
        Request::Diagnose => {
            let now = hub.snapshot();
            let usb = |d: &&ConnectedDevice| d.link == Link::Usb;
            let seen = now.connected.iter().filter(usb).count();
            let archives = &now.imports.archives;
            let checks = diagnose(&System::default(), &now.bus, seen, archives).await;
            Ok(Reply::Diagnosis(checks))
        }
        Request::Hello { .. } | Request::Subscribe => Err(Failure {
            code: ErrorCode::BadRequest,
            message: "That request is not valid here.".into(),
        }),
        Request::Picture { udid, key, size } => {
            let path = gallery.picture(udid, key, size).await?;
            Ok(Reply::Picture {
                path: path.to_string_lossy().into_owned(),
            })
        }
        // These read files and can wait for the store, which must not hold up others.
        request => {
            let app = app.clone();
            tokio::task::spawn_blocking(move || handle_slow(&app, request))
                .await
                .unwrap_or_else(|error| {
                    tracing::error!(%error, "a request ended early");
                    Err(Failure {
                        code: ErrorCode::Internal,
                        message: "The service ran into an error. Its log has the details.".into(),
                    })
                })
        }
    }
}

fn handle_slow(app: &App, request: Request) -> Result<Reply, Failure> {
    let App {
        importer,
        gallery,
        pasteboard,
        explorer,
        ..
    } = app;
    match request {
        Request::Browse { filter } => gallery.browse(&filter).map(Reply::Outline),
        Request::Assets {
            filter,
            offset,
            limit,
        } => gallery
            .assets(&filter, offset, limit)
            .map(|(revision, assets)| Reply::Assets { revision, assets }),
        Request::ChooseBackupFolder { path } => app.backups.choose(&path).map(|()| Reply::Done),
        Request::StartBackup { udid, confirmed } => {
            app.backups.start(&udid, confirmed).map(|()| Reply::Done)
        }
        Request::InstalledApps { udid } => app.inspector.apps(&udid).map(Reply::InstalledApps),
        Request::DeveloperMode { udid } => app
            .inspector
            .developer_mode(&udid)
            .map(Reply::DeveloperMode),
        Request::CrashReports { udid } => app.inspector.crashes(&udid).map(Reply::CrashReports),
        Request::ReadLog {
            udid,
            seconds,
            confirmed,
        } => app
            .inspector
            .read_log(&udid, seconds, confirmed)
            .map(Reply::Log),
        Request::AppLock => app.lock.minutes().map(Reply::AppLock),
        Request::SetAppLock {
            present,
            new,
            minutes,
        } => {
            let (present, new) = (present.map(|p| p.0), new.map(|p| p.0));
            app.lock
                .set(present.as_deref(), new.as_deref(), minutes)
                .map(|()| Reply::Done)
        }
        Request::Unlock { password } => app.lock.unlock(&password.0).map(|()| Reply::Done),
        Request::RemoveAppLock => app.lock.remove().map(|()| Reply::Done),
        Request::Integrations => {
            let state = app.extend.state()?;
            Ok(Reply::Integrations(Box::new(state)))
        }
        Request::SetApi { settings } => app.extend.set_api(settings).map(|()| Reply::Done),
        Request::AddToken { name, can_act } => app
            .extend
            .add_token(&name, can_act)
            .map(|secret| Reply::Secret(Hidden(secret))),
        Request::RemoveToken { id } => app.extend.remove_token(&id).map(|()| Reply::Done),
        Request::AddHook { url, events } => app
            .extend
            .add_hook(&url, events)
            .map(|secret| Reply::Secret(Hidden(secret))),
        Request::RemoveHook { id } => app.extend.remove_hook(&id).map(|()| Reply::Done),
        Request::AddAddon { path } => app.extend.add_addon(&path).map(|()| Reply::Done),
        Request::AllowAddon { id, digest } => app
            .extend
            .allow_addon(&id, digest.as_deref())
            .map(|()| Reply::Done),
        Request::RemoveAddon { id } => app.extend.remove_addon(&id).map(|()| Reply::Done),
        Request::TestIntegration { target } => app.extend.test(&target).map(|()| Reply::Done),
        Request::ClearPictures => {
            gallery.clear_pictures();
            Ok(Reply::Done)
        }
        Request::ForgetLog { id } => {
            app.inspector.forget_log(id);
            Ok(Reply::Done)
        }
        Request::SaveInspected {
            udid,
            what,
            folder,
            plain,
        } => {
            let (path, left_out) = app.inspector.save(&udid, &what, &folder, plain)?;
            Ok(Reply::Saved {
                path: path.to_string_lossy().into_owned(),
                left_out,
            })
        }
        Request::StopBackup => app.backups.stop_asked().map(|()| Reply::Done),
        Request::CheckBackup { udid, id } => app.backups.check(&udid, &id).map(|()| Reply::Done),
        Request::RemoveBackup { udid, id } => app.backups.remove(&udid, &id).map(|()| Reply::Done),
        Request::CompareBackups { udid, old, new } => app
            .backups
            .compare(&udid, &old, &new)
            .map(Reply::BackupDifference),
        Request::BackupEncryption { udid } => {
            app.backups.is_encrypted(&udid).map(Reply::BackupEncryption)
        }
        Request::ProtectBackups { udid, password, on } => app
            .backups
            .protect(&udid, password.0, on)
            .map(|()| Reply::Done),
        Request::OpenBackup { udid, id, password } => app
            .backups
            .open(&udid, &id, password.as_ref().map(|p| p.0.as_str()))
            .map(Reply::BackupContents),
        Request::CloseBackup => {
            app.backups.close();
            Ok(Reply::Done)
        }
        Request::BackupItems {
            udid,
            id,
            of,
            offset,
            limit,
        } => app
            .backups
            .items(&udid, &id, &of, offset, limit)
            .map(Reply::BackupItems),
        Request::SaveRule { rule } => app.rules.save(&rule).map(|()| Reply::Done),
        Request::RemoveRule { id } => app.rules.remove(&id).map(|()| Reply::Done),
        Request::RunRule { id, device } => app.rules.run_now(&id, device).map(|()| Reply::Done),
        Request::StopRule { id } => {
            app.rules.stop(&id);
            Ok(Reply::Done)
        }
        Request::PreviewRule { rule, device } => {
            app.rules.preview(&rule, device).map(Reply::RulePreview)
        }
        Request::PlanRestore {
            target,
            udid,
            id,
            password,
        } => app
            .backups
            .plan_restore(&target, &udid, &id, password.map(|p| p.0))
            .map(|plan| Reply::RestorePlan(Box::new(plan))),
        Request::RestoreBackup { token, name } => {
            app.backups.restore(&token, &name).map(|()| Reply::Done)
        }
        Request::ExtractBackup {
            udid,
            id,
            wanted,
            folder,
        } => app
            .backups
            .extract(&udid, &id, wanted, &folder)
            .map(|()| Reply::Done),
        Request::Usage => app.drives.report().map(Reply::Usage),
        Request::SendFiles { phone, paths } => app
            .exchange
            .send_files(&phone, &paths)
            .map(|()| Reply::Done),
        Request::Pieces { udid, key } => gallery.pieces(&udid, &key).map(Reply::Pieces),
        Request::Settings => app.hub.settings().map(Reply::Settings),
        Request::SaveSettings { settings } => {
            // First, so that a failure leaves the setting as it was.
            let was = app.hub.settings()?.desktop;
            let (was_on, is_on) = (was.start_with_session, settings.desktop.start_with_session);
            let (was_shown, is_shown) = (was.file_managers, settings.desktop.file_managers);
            if is_shown != was_shown {
                let phones = app.hub.snapshot().wireless.phones;
                let phones = is_shown.then_some(phones.as_slice());
                show_in_file_managers(&app.shared, phones).map_err(|error| Failure {
                    code: ErrorCode::Internal,
                    message: format!("The menus of file managers could not be changed: {error}."),
                })?;
            }
            if is_on != was_on {
                start_with_session(&app.autostart, is_on).map_err(|error| {
                    if is_shown != was_shown {
                        let phones = app.hub.snapshot().wireless.phones;
                        let phones = was_shown.then_some(phones.as_slice());
                        let _ = show_in_file_managers(&app.shared, phones);
                    }
                    Failure {
                        code: ErrorCode::Internal,
                        message: format!(
                            "The start with the session could not be changed: {error}."
                        ),
                    }
                })?;
            }
            if let Err(failure) = app.hub.save_settings(&settings) {
                if is_on != was_on {
                    let _ = start_with_session(&app.autostart, was_on);
                }
                if is_shown != was_shown {
                    let phones = app.hub.snapshot().wireless.phones;
                    let phones = was_shown.then_some(phones.as_slice());
                    let _ = show_in_file_managers(&app.shared, phones);
                }
                return Err(failure);
            }
            // Whoever switches this off does not want the other way either.
            if was_on
                && !is_on
                && let Err(error) = units::turn_off(&app.units, &units::systemctl)
            {
                tracing::warn!(%error, "the units of systemd could not be switched off");
            }
            pasteboard.configure()?;
            Ok(Reply::Done)
        }
        Request::Scan { udid } => importer.rescan(&udid).map(|()| Reply::Done),
        Request::AddArchive { path } => importer.add_archive(&path).map(Reply::Archive),
        Request::CheckFolder { id, contents } => {
            app.keeper.check(&id, contents).map(|()| Reply::Done)
        }
        Request::AddReplica {
            archive,
            path,
            confirmed,
        } => app
            .keeper
            .add_replica(&archive, &path, confirmed)
            .map(Reply::Replica),
        Request::RemoveReplica { id } => app.keeper.remove_replica(&id).map(|()| Reply::Done),
        Request::PreviewReplica { id, contents } => {
            app.keeper.preview(&id, contents).map(|()| Reply::Done)
        }
        Request::ApplyReplica { id, plan, displace } => {
            app.keeper.apply(&id, plan, displace).map(|()| Reply::Done)
        }
        Request::StopUpkeep { id } => {
            app.keeper.stop(&id);
            Ok(Reply::Done)
        }
        Request::UpkeepItems { id, offset, limit } => {
            let (items, more) = app.keeper.items(&id, offset, limit);
            Ok(Reply::UpkeepItems { items, more })
        }
        Request::Displaced { id, offset, limit } => app
            .keeper
            .displaced(&id, offset, limit)
            .map(|(files, more)| Reply::Displaced { files, more }),
        Request::Restore { id, run, path } => {
            app.keeper.restore(&id, &run, &path).map(|()| Reply::Done)
        }
        Request::Export { from, output, what } => {
            let assets = match from {
                ExportFrom::Items { assets } => assets,
                ExportFrom::Saved { filter } => gallery.saved(&filter)?,
            };
            app.exporter.start(assets, &output, what)?;
            Ok(Reply::Done)
        }
        Request::ApplyExport { plan } => app.exporter.apply(plan).map(|()| Reply::Done),
        Request::StopExport => {
            app.exporter.stop();
            Ok(Reply::Done)
        }
        Request::DismissExport => {
            app.exporter.dismiss();
            Ok(Reply::Done)
        }
        Request::ExportItems { offset, limit } => {
            let (items, more) = app.exporter.items(offset, limit);
            Ok(Reply::ExportItems { items, more })
        }
        Request::SharingApps { udid } => explorer.apps(&udid),
        Request::ListFiles { place, folder } => explorer.list(&place, &folder),
        Request::FindFiles {
            place,
            folder,
            text,
        } => explorer.find(&place, &folder, &text),
        Request::FileDetails { place, path } => explorer.details(&place, &path),
        Request::OpenFile { place, path } => explorer.open_file(&place, &path),
        Request::MakeFolder { place, path } => {
            explorer.make_folder(&place, &path).map(|()| Reply::Done)
        }
        Request::RenameFile { place, path, name } => {
            explorer.rename(&place, &path, &name).map(|()| Reply::Done)
        }
        Request::RemoveFiles {
            place,
            paths,
            forever,
        } => explorer
            .remove(&place, &paths, forever)
            .map(|()| Reply::Done),
        Request::CopyFiles {
            from,
            paths,
            to,
            folder,
        } => explorer
            .copy(from, &paths, to, &folder)
            .map(|()| Reply::Done),
        Request::StopCopy => {
            explorer.stop_copy();
            Ok(Reply::Done)
        }
        Request::DismissCopy => {
            explorer.dismiss_copy();
            Ok(Reply::Done)
        }
        Request::Mount { place } => explorer.mount(&place),
        Request::Unmount { path } => explorer.unmount(&path).map(|()| Reply::Done),
        Request::AddBookmark(bookmark) => explorer.add_bookmark(bookmark).map(|()| Reply::Done),
        Request::RemoveBookmark { place, path } => explorer
            .remove_bookmark(&place, &path)
            .map(|()| Reply::Done),
        Request::PairingCode => {
            let (code, until) = app.exchange.pairing_code()?;
            Ok(Reply::PairingCode { code, until })
        }
        Request::AnswerPhone {
            request,
            rights,
            replaces,
        } => app
            .exchange
            .answer_phone(request, rights, replaces)
            .map(|()| Reply::Done),
        Request::ChangePhone { id, name, rights } => app
            .exchange
            .change_phone(&id, &name, rights)
            .map(|()| Reply::Done),
        Request::RemovePhone { id } => app.exchange.remove_phone(&id).map(|()| Reply::Done),
        Request::ShareClipboard { minutes } => {
            app.exchange.share_clipboard(minutes).map(|()| Reply::Done)
        }
        Request::AllowControl { id, grant, minutes } => app
            .exchange
            .allow_control(&id, grant, minutes)
            .map(|()| Reply::Done),
        Request::AnswerScreen { id, accept } => {
            let controls = &app.exchange.controls;
            controls.answer(id, accept).map(|()| Reply::Done)
        }
        Request::SwitchMirror { on } => {
            app.mirror.switch(on);
            Ok(Reply::Done)
        }
        Request::SaveMirror { settings } => app.mirror.save(settings).map(|()| Reply::Done),
        Request::MirrorSound { sound } => app.mirror.set_sound(sound).map(|()| Reply::Done),
        Request::MirrorOutputs => tokio::runtime::Handle::current()
            .block_on(app.mirror.outputs())
            .map(Reply::MirrorOutputs),
        Request::ForgetMirrored => app.mirror.forget().map(|()| Reply::Done),
        Request::StayUnlocked => {
            app.hub.change_handoff(|handoff| handoff.locking = None);
            Ok(Reply::Done)
        }
        Request::SendNote { phone, kind, text } => app
            .exchange
            .send_note(&phone, kind, &text)
            .map(|()| Reply::Done),
        Request::FinishNote { id } => {
            let notes = &app.exchange.notes;
            notes.finish(&id, None).map(|()| Reply::Done)
        }
        Request::RemoveNote { id } => app.exchange.notes.remove(&id).map(|()| Reply::Done),
        Request::NoteText { id } => {
            let (text, link) = app.exchange.notes.text(&id)?;
            Ok(Reply::NoteText { text, link })
        }
        Request::ShareClip { id } => app.exchange.share_clip(id).map(|()| Reply::Done),
        Request::AnswerOffer { id, accept } => {
            app.exchange.answer_offer(&id, accept).map(|()| Reply::Done)
        }
        Request::RemoveExchange { id } => app.exchange.remove_exchange(&id).map(|()| Reply::Done),
        Request::RetryWireless => {
            app.retry_wireless.notify_one();
            Ok(Reply::Done)
        }
        Request::StartImport {
            udid,
            archive,
            selection,
            on_conflict,
        } => importer
            .start(&udid, &archive, &selection, on_conflict)
            .map(Reply::Import),
        Request::ImportOnConnect { udid, on } => {
            importer.import_on_connect(&udid, on).map(|()| Reply::Done)
        }
        Request::PauseImport { job } => importer.pause(job).map(|()| Reply::Done),
        Request::ResumeImport { job } => importer.resume(job).map(|()| Reply::Done),
        Request::CancelImport { job } => importer.cancel(job).map(|()| Reply::Done),
        Request::ImportFirst { job } => importer.put_first(job).map(|()| Reply::Done),
        Request::ImportTotals => importer.totals().map(Reply::ImportTotals),
        Request::ImportReport { job, after } => {
            importer.report(job, after).map(Reply::ImportReport)
        }
        Request::RetryFailed { job } => importer.retry_failed(job).map(|()| Reply::Done),
        Request::Clips {
            search,
            offset,
            limit,
        } => pasteboard.page(&search.0, offset, limit).map(Reply::Clips),
        Request::AddClip { text } => pasteboard.add_text(text.0).map(|()| Reply::Done),
        Request::CopyClip { id } => pasteboard.copy(id).map(|()| Reply::Done),
        Request::ClipText { id } => pasteboard
            .text(id)
            .map(|text| Reply::ClipText(Hidden(text))),
        Request::ClipPicture { id } => pasteboard
            .picture(id)
            .map(|picture| Reply::ClipPicture(Hidden(picture))),
        Request::PinClip { id, on } => pasteboard.pin(id, on).map(|()| Reply::Done),
        Request::RemoveClip { id } => pasteboard.remove(id).map(|()| Reply::Done),
        Request::ClearClips => pasteboard.clear().map(|()| Reply::Done),
        Request::SetPrivate { on, minutes } => {
            pasteboard.set_private(on, minutes).map(|()| Reply::Done)
        }
        Request::Failures { job } => importer.failures(job).map(Reply::Failures),
        _ => Err(Failure {
            code: ErrorCode::BadRequest,
            message: "That request is not valid here.".into(),
        }),
    }
}

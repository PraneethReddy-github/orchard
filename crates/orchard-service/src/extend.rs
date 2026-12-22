//! Everything that other programs get from Orchard: answers over HTTP, news for addresses, and
//! add-ons. All of it is off until somebody sets it up.

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use orchard_core::extend::{
    API, Addon, ApiSettings, Delivery, DeliveryState, Event, EventKind, Hook, Integrations,
    Manifest, Permission, Token, events, read_addon,
};
use orchard_core::protocol::{ErrorCode, Failure, Snapshot};
use orchard_core::store::{Store, StoreError};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::sync::{Notify, watch};

use crate::addons::{Run, install};
use crate::applock::random;
use crate::hub::{Hub, lock, storage};
use crate::rules::Rules;
use crate::{api, hooks};

const SHOWN: u16 = 20;
const MOST_OF_A_KIND: usize = 50;
const LONGEST_RUN: Duration = Duration::from_secs(120);
/// Until an address is tried again after each failure.
const AGAIN: [i64; 4] = [60, 300, 1800, 7200];

#[derive(Clone, Serialize, Deserialize)]
struct StoredToken {
    token: Token,
    hash: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct StoredHook {
    hook: Hook,
    secret: String,
}

pub struct Extend {
    hub: Arc<Hub>,
    store: Arc<Mutex<Store>>,
    rules: Arc<Rules>,
    addons: PathBuf,
    data: PathBuf,
    api: watch::Sender<ApiSettings>,
    api_problem: Mutex<Option<String>>,
    tokens: Mutex<Vec<StoredToken>>,
    /// Held while something is changed, so that two changes do not lose each other.
    editing: Mutex<()>,
    wake: Notify,
    /// When the last event happened that everybody was told about.
    told: Mutex<i64>,
    /// Held for reading while an add-on runs, so that what runs is what was looked at.
    files: tokio::sync::RwLock<()>,
}

impl Extend {
    /// `folder` holds the add-ons and what they keep.
    pub fn new(
        hub: Arc<Hub>,
        store: Arc<Mutex<Store>>,
        rules: Arc<Rules>,
        folder: PathBuf,
    ) -> Result<Arc<Self>, StoreError> {
        let (api, tokens, told) = {
            let store = lock(&store);
            store.recover_deliveries()?;
            (
                store.value("api")?.unwrap_or_default(),
                store.value("tokens")?.unwrap_or_default(),
                match store.value("told")? {
                    Some(told) => told,
                    None => {
                        let told = now();
                        store.set_value("told", &told)?;
                        told
                    }
                },
            )
        };
        Ok(Arc::new(Self {
            hub,
            store,
            rules,
            addons: folder.join("addons"),
            data: folder.join("addon-data"),
            api: watch::Sender::new(api),
            api_problem: Mutex::default(),
            tokens: Mutex::new(tokens),
            editing: Mutex::default(),
            wake: Notify::new(),
            told: Mutex::new(told),
            files: tokio::sync::RwLock::default(),
        }))
    }

    /// Runs until the service ends.
    pub async fn run(self: Arc<Self>) {
        // Tasks of their own, so that nothing here holds up the devices.
        let mut parts = tokio::task::JoinSet::new();
        parts.spawn(self.clone().follow());
        parts.spawn(self.clone().deliver());
        parts.spawn(self.listen());
        while parts.join_next().await.is_some() {}
    }

    /// Starts with what ended while nobody was told, because the service was cut off.
    async fn follow(self: Arc<Self>) {
        let mut snapshots = self.hub.subscribe();
        let mut before: Option<Snapshot> = None;
        loop {
            let after = snapshots.borrow_and_update().clone();
            let since = *lock(&self.told);
            let news = events(before.as_ref(), &after, since, now());
            if !news.is_empty() {
                let own = self.clone();
                let added = tokio::task::spawn_blocking(move || own.announce(&news)).await;
                if !matches!(added, Ok(Ok(()))) {
                    // The state before stays, so the same news is found again.
                    tracing::error!("news could not be kept, and is tried again");
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    continue;
                }
            }
            before = Some(after);
            if snapshots.changed().await.is_err() {
                return;
            }
        }
    }

    fn announce(&self, news: &[Event]) -> Result<(), Failure> {
        let hooks = self.stored_hooks()?;
        let addons = self.read_addons()?;
        let store = lock(&self.store);
        for event in news {
            let hooks = hooks.iter().filter(|h| h.hook.events.contains(&event.kind));
            let hooks = hooks.map(|h| format!("hook:{}", h.hook.id));
            let addons = addons.iter().filter(|addon| {
                let wants = |m: &Manifest| m.events.contains(&event.kind);
                addon.allowed && addon.manifest.as_ref().is_some_and(wants)
            });
            for target in hooks.chain(addons.map(|a| format!("addon:{}", a.id))) {
                store.add_delivery(&target, event, now()).map_err(storage)?;
            }
        }
        let told = news.iter().map(|event| event.at).max().unwrap_or(0);
        let told = told.max(*lock(&self.told));
        store.set_value("told", &told).map_err(storage)?;
        drop(store);
        *lock(&self.told) = told;
        self.wake.notify_one();
        Ok(())
    }

    /// shortcut: one after another, so a slow receiver holds up the others for at most two
    /// minutes. Give each its own queue if somebody has many.
    async fn deliver(self: Arc<Self>) {
        loop {
            let next = lock(&self.store).next_delivery(now());
            let wait = match next {
                Ok((Some(delivery), _)) => {
                    if let Err(error) = self.hand_over(&delivery).await {
                        tracing::error!(%error, "a delivery could not be noted");
                        tokio::time::sleep(Duration::from_secs(60)).await;
                    }
                    continue;
                }
                Ok((None, Some(due))) => {
                    Duration::from_millis((due - now()).clamp(10, 60_000).unsigned_abs())
                }
                _ => Duration::from_secs(60),
            };
            tokio::select! {
                () = self.wake.notified() => {}
                () = tokio::time::sleep(wait) => {}
            }
        }
    }

    async fn hand_over(self: &Arc<Self>, delivery: &Delivery) -> Result<(), StoreError> {
        let note = |state, due, answer: Option<&str>| {
            lock(&self.store).set_delivery(delivery.id, state, due, answer)
        };
        note(DeliveryState::Started, None, None)?;
        let result = match delivery.target.split_once(':') {
            Some(("hook", id)) => self.tell(id, &delivery.event).await,
            Some(("addon", id)) => self.start_addon(id, &delivery.event).await,
            _ => Err(Problem::Final("There is no such receiver.".into())),
        };
        match result {
            Ok(answer) => note(DeliveryState::Done, None, Some(&answer)),
            Err(Problem::Final(why)) => note(DeliveryState::Failed, None, Some(&why)),
            Err(Problem::ForNow(why)) => match AGAIN.get(delivery.tries as usize) {
                Some(seconds) => {
                    let due = now() + seconds * 1000;
                    note(DeliveryState::Waiting, Some(due), Some(&why))
                }
                None => note(DeliveryState::Failed, None, Some(&why)),
            },
        }
    }

    async fn tell(&self, id: &str, event: &Event) -> Result<String, Problem> {
        let hooks = self
            .stored_hooks()
            .map_err(|f| Problem::ForNow(f.message))?;
        let hook = hooks.into_iter().find(|h| h.hook.id == id);
        let hook = hook.ok_or_else(|| Problem::Final("The address was removed.".into()))?;
        hooks::send(&hook.hook.url, &hook.secret, event)
            .await
            .map(|()| "Received.".into())
            .map_err(Problem::ForNow)
    }

    async fn start_addon(self: &Arc<Self>, id: &str, event: &Event) -> Result<String, Problem> {
        let gone = || Problem::Final("It was removed, changed or is not allowed any more.".into());
        let _files = self.files.read().await;
        let own = self.clone();
        let addons = tokio::task::spawn_blocking(move || own.read_addons()).await;
        let addons = addons
            .map_err(|error| Problem::ForNow(error.to_string()))?
            .map_err(|f| Problem::ForNow(f.message))?;
        let addon = addons.into_iter().find(|a| a.id == id && a.allowed);
        let manifest = addon.and_then(|a| a.manifest).ok_or_else(gone)?;
        let mut archive = None;
        if let Some(wanted) = &event.archive
            && manifest.permissions.contains(&Permission::Archive)
        {
            let archives = self.hub.snapshot().imports.archives;
            let path = archives.into_iter().find(|a| a.id == *wanted);
            let path = path.map(|a| PathBuf::from(a.path)).filter(|p| p.is_dir());
            archive = Some(path.ok_or_else(|| {
                Problem::ForNow("The drive with the import folder is not connected.".into())
            })?);
        }
        let run = Run {
            manifest: &manifest,
            folder: &self.addons.join(id),
            data: &self.data.join(id),
            archive: archive.as_deref(),
            time: LONGEST_RUN,
        };
        // Whatever it did until it failed would be done twice by another try.
        run.start(event).await.map_err(Problem::Final)
    }

    async fn listen(self: Arc<Self>) {
        let mut wanted = self.api.subscribe();
        loop {
            let ApiSettings { on, port } = wanted.borrow_and_update().clone();
            *lock(&self.api_problem) = None;
            let serve = async {
                if !on {
                    return std::future::pending().await;
                }
                let listener = match TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await {
                    Ok(listener) => listener,
                    Err(error) => {
                        *lock(&self.api_problem) = Some(match error.kind() {
                            std::io::ErrorKind::AddrInUse => {
                                format!("Another program uses port {port}.")
                            }
                            _ => format!("Port {port} cannot be used: {error}."),
                        });
                        // Whoever has the port may let go of it.
                        return tokio::time::sleep(Duration::from_secs(60)).await;
                    }
                };
                if let Err(error) = axum::serve(listener, api::router(self.clone(), port)).await {
                    tracing::error!(%error, "the interface for programs ended");
                }
            };
            tokio::select! {
                () = serve => {}
                changed = wanted.changed() => if changed.is_err() {
                    return;
                }
            }
        }
    }

    pub(crate) fn snapshot(&self) -> Snapshot {
        self.hub.snapshot()
    }

    pub(crate) fn run_rule(&self, id: &str) -> Result<(), Failure> {
        self.rules.run_now(id, None)
    }

    pub(crate) fn answers_on(&self, port: u16) -> bool {
        *self.api.borrow() == ApiSettings { on: true, port }
    }

    /// Whether a token may also change something. `None` if there is no such token.
    pub(crate) fn may_act(&self, token: &str) -> Option<bool> {
        // Only the hashes are compared, so the time it takes tells nothing about a token.
        let hash = hash(token);
        let tokens = lock(&self.tokens);
        let token = tokens.iter().find(|t| t.hash == hash)?;
        Some(token.token.can_act)
    }

    pub fn state(&self) -> Result<Integrations, Failure> {
        let addons = self.read_addons()?;
        let tokens = lock(&self.tokens).iter().map(|t| t.token.clone()).collect();
        Ok(Integrations {
            api: self.api.borrow().clone(),
            api_problem: lock(&self.api_problem).clone(),
            tokens,
            hooks: self.stored_hooks()?.into_iter().map(|h| h.hook).collect(),
            addons,
            deliveries: lock(&self.store).deliveries(SHOWN).map_err(storage)?,
        })
    }

    pub fn set_api(&self, api: ApiSettings) -> Result<(), Failure> {
        if api.port < 1024 {
            return Err(refused("The port must be 1024 or higher."));
        }
        self.keep("api", &api)?;
        self.api.send_replace(api);
        Ok(())
    }

    /// Returns the token, which nobody can see again.
    pub fn add_token(&self, name: &str, can_act: bool) -> Result<String, Failure> {
        let _editing = lock(&self.editing);
        let mut tokens = lock(&self.tokens).clone();
        room(tokens.len())?;
        let name = name.trim();
        if name.is_empty() || name.chars().count() > 60 || name.contains(char::is_control) {
            return Err(refused("Give it a name of up to 60 letters."));
        }
        let secret = format!("orchard_{}", secret()?);
        tokens.push(StoredToken {
            hash: hash(&secret),
            token: Token {
                id: uuid::Uuid::new_v4().to_string(),
                name: name.into(),
                can_act,
                made: now(),
            },
        });
        self.keep("tokens", &tokens)?;
        *lock(&self.tokens) = tokens;
        Ok(secret)
    }

    pub fn remove_token(&self, id: &str) -> Result<(), Failure> {
        let _editing = lock(&self.editing);
        let mut tokens = lock(&self.tokens).clone();
        tokens.retain(|t| t.token.id != id);
        self.keep("tokens", &tokens)?;
        *lock(&self.tokens) = tokens;
        Ok(())
    }

    /// Returns the secret that signs what is sent.
    pub fn add_hook(&self, url: &str, events: Vec<EventKind>) -> Result<String, Failure> {
        let _editing = lock(&self.editing);
        hooks::checked(url).map_err(refused)?;
        if events.is_empty() {
            return Err(refused("Choose what it should be told."));
        }
        let mut hooks = self.stored_hooks()?;
        room(hooks.len())?;
        let secret = secret()?;
        hooks.push(StoredHook {
            hook: Hook {
                id: uuid::Uuid::new_v4().to_string(),
                url: url.into(),
                events,
            },
            secret: secret.clone(),
        });
        self.keep("hooks", &hooks)?;
        Ok(secret)
    }

    pub fn remove_hook(&self, id: &str) -> Result<(), Failure> {
        let _editing = lock(&self.editing);
        let mut hooks = self.stored_hooks()?;
        hooks.retain(|h| h.hook.id != id);
        self.keep("hooks", &hooks)?;
        let store = lock(&self.store);
        store
            .drop_deliveries(&format!("hook:{id}"))
            .map_err(storage)
    }

    /// Copies an add-on. It does nothing until somebody allows it.
    pub fn add_addon(&self, path: &str) -> Result<(), Failure> {
        let _editing = lock(&self.editing);
        let from = PathBuf::from(path);
        if !from.is_absolute() {
            return Err(refused("The folder needs a full path."));
        }
        let (manifest, _, files) = read_addon(&from).map_err(|e| refused(&format!("{e}.")))?;
        let _files = self.files.blocking_write();
        install(&from, &files, &manifest.id, &self.addons)
            .map_err(|error| refused(&format!("The add-on could not be copied: {error}.")))
    }

    /// `digest` stands for exactly what the person saw.
    pub fn allow_addon(&self, id: &str, digest: Option<&str>) -> Result<(), Failure> {
        let _editing = lock(&self.editing);
        let mut allowed = self.allowed()?;
        match digest {
            Some(digest) => {
                let addon = self.read_addons()?.into_iter().find(|a| a.id == id);
                if addon.is_none_or(|a| a.digest != digest || a.problem.is_some()) {
                    return Err(refused("The add-on has changed. Look at it again."));
                }
                allowed.insert(id.into(), digest.into());
            }
            None => drop(allowed.remove(id)),
        }
        self.keep("addons", &allowed)
    }

    /// With everything that it kept.
    pub fn remove_addon(&self, id: &str) -> Result<(), Failure> {
        // Only what is in the list, so that no name can lead elsewhere.
        if !self.read_addons()?.iter().any(|a| a.id == id) {
            return Err(refused("There is no such add-on."));
        }
        self.allow_addon(id, None)?;
        let _files = self.files.blocking_write();
        for folder in [&self.addons, &self.data] {
            match std::fs::remove_dir_all(folder.join(id)) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(refused(&format!("Something is left of it: {error}.")));
                }
                _ => {}
            }
        }
        let store = lock(&self.store);
        store
            .drop_deliveries(&format!("addon:{id}"))
            .map_err(storage)
    }

    /// `target` as in a delivery.
    pub fn test(&self, target: &str) -> Result<(), Failure> {
        let state = self.state()?;
        let is_known = state
            .hooks
            .iter()
            .any(|h| target == format!("hook:{}", h.id));
        let is_ready = |a: &Addon| a.allowed && target == format!("addon:{}", a.id);
        if !is_known && !state.addons.iter().any(is_ready) {
            return Err(refused("There is no such receiver, or it is not allowed."));
        }
        let event = Event {
            api: API,
            id: format!("test-{}", uuid::Uuid::new_v4()),
            kind: EventKind::Test,
            at: now(),
            ok: true,
            files: None,
            failed: None,
            archive: None,
        };
        let added = lock(&self.store).add_delivery(target, &event, now());
        added.map_err(storage)?;
        self.wake.notify_one();
        Ok(())
    }

    fn read_addons(&self) -> Result<Vec<Addon>, Failure> {
        let allowed = self.allowed()?;
        let mut found = Vec::new();
        for entry in std::fs::read_dir(&self.addons)
            .into_iter()
            .flatten()
            .flatten()
        {
            let Ok(id) = entry.file_name().into_string() else {
                continue;
            };
            if id.starts_with('.') {
                continue;
            }
            let read = read_addon(&entry.path()).map_err(|error| format!("{error}."));
            let read = read.and_then(|(manifest, digest, _)| match manifest.id == id {
                true => Ok((manifest, digest)),
                false => Err("Its folder has another name than itself.".into()),
            });
            found.push(match read {
                Ok((manifest, digest)) => Addon {
                    allowed: allowed.get(&id) == Some(&digest),
                    id,
                    manifest: Some(manifest),
                    digest,
                    problem: None,
                },
                Err(problem) => Addon {
                    id,
                    manifest: None,
                    digest: String::new(),
                    allowed: false,
                    problem: Some(problem),
                },
            });
        }
        found.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(found)
    }

    fn allowed(&self) -> Result<BTreeMap<String, String>, Failure> {
        let allowed = lock(&self.store).value("addons").map_err(storage)?;
        Ok(allowed.unwrap_or_default())
    }

    fn stored_hooks(&self) -> Result<Vec<StoredHook>, Failure> {
        let hooks = lock(&self.store).value("hooks").map_err(storage)?;
        Ok(hooks.unwrap_or_default())
    }

    fn keep(&self, key: &str, value: &impl Serialize) -> Result<(), Failure> {
        lock(&self.store).set_value(key, value).map_err(storage)
    }
}

enum Problem {
    /// Worth another try later.
    ForNow(String),
    Final(String),
}

fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn hash(token: &str) -> String {
    let hash = Sha256::digest(token);
    hash.iter().map(|b| format!("{b:02x}")).collect()
}

fn secret() -> Result<String, Failure> {
    let bytes = random::<32>()?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn room(count: usize) -> Result<(), Failure> {
    match count < MOST_OF_A_KIND {
        true => Ok(()),
        false => Err(refused("There are too many already. Remove one first.")),
    }
}

fn refused(message: &str) -> Failure {
    Failure {
        code: ErrorCode::BadRequest,
        message: message.into(),
    }
}

//! A password for the window. It keeps somebody who sits down at an open session from looking
//! around. It protects nothing from programs or people that can use this account.

use std::io::Read;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use orchard_core::protocol::{ErrorCode, Failure};
use orchard_core::store::Store;
use pbkdf2::pbkdf2_hmac;
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use crate::hub::{lock, storage};

const KEY: &str = "lock";
const ROUNDS: u32 = 600_000;
const SHORTEST: usize = 4;
/// Longest time without any input after which the window can lock itself.
const LONGEST: u16 = 240;
const TRIES: u32 = 5;
const PAUSE: Duration = Duration::from_secs(30);

#[derive(Serialize, Deserialize)]
struct Secret {
    salt: [u8; 16],
    rounds: u32,
    hash: [u8; 32],
    minutes: u16,
}

pub struct AppLock {
    store: Arc<Mutex<Store>>,
    /// Wrong tries in a row and the last one. Held while a try is checked, so that nobody gets
    /// more tries by making them at the same time.
    tries: Mutex<(u32, Option<Instant>)>,
    pause: Duration,
}

impl AppLock {
    pub fn new(store: Arc<Mutex<Store>>) -> Arc<Self> {
        Arc::new(Self::with(store, PAUSE))
    }

    fn with(store: Arc<Mutex<Store>>, pause: Duration) -> Self {
        Self {
            store,
            tries: Mutex::default(),
            pause,
        }
    }

    /// Minutes without input after which the window locks, or 0 if it only does at its start.
    /// `None` without a password.
    pub fn minutes(&self) -> Result<Option<u16>, Failure> {
        Ok(self.secret()?.map(|secret| secret.minutes))
    }

    pub fn set(
        &self,
        present: Option<&str>,
        new: Option<&str>,
        minutes: u16,
    ) -> Result<(), Failure> {
        let mut tries = lock(&self.tries);
        let secret = self.secret()?;
        if let Some(secret) = &secret {
            self.check(&mut tries, secret, present.unwrap_or_default())?;
        }
        if minutes > LONGEST {
            return Err(refused(format!("Choose at most {LONGEST} minutes.")));
        }
        let secret = match (new, secret) {
            (Some(new), _) if new.chars().count() < SHORTEST => {
                return Err(refused(format!("Use at least {SHORTEST} characters.")));
            }
            (Some(new), _) => {
                let salt = random()?;
                Secret {
                    salt,
                    rounds: ROUNDS,
                    hash: hash(new, &salt, ROUNDS),
                    minutes,
                }
            }
            (None, Some(secret)) => Secret { minutes, ..secret },
            (None, None) => return Err(refused("Choose a password.".into())),
        };
        self.keep(Some(secret))
    }

    pub fn unlock(&self, password: &str) -> Result<(), Failure> {
        let mut tries = lock(&self.tries);
        match self.secret()? {
            Some(secret) => self.check(&mut tries, &secret, password),
            None => Ok(()),
        }
    }

    /// Also without the password, because whoever can ask for this can read everything anyway.
    pub fn remove(&self) -> Result<(), Failure> {
        *lock(&self.tries) = (0, None);
        self.keep(None)
    }

    fn check(
        &self,
        tries: &mut (u32, Option<Instant>),
        secret: &Secret,
        password: &str,
    ) -> Result<(), Failure> {
        let (wrong, last) = *tries;
        if wrong >= TRIES && last.is_some_and(|last| last.elapsed() < self.pause) {
            return Err(refused(
                "Too many wrong passwords. Wait half a minute.".into(),
            ));
        }
        if hash(password, &secret.salt, secret.rounds) == secret.hash {
            *tries = (0, None);
            return Ok(());
        }
        *tries = (wrong.saturating_add(1), Some(Instant::now()));
        Err(refused("That is not the password.".into()))
    }

    fn secret(&self) -> Result<Option<Secret>, Failure> {
        let secret: Option<Option<Secret>> = lock(&self.store).value(KEY).map_err(storage)?;
        Ok(secret.flatten())
    }

    fn keep(&self, secret: Option<Secret>) -> Result<(), Failure> {
        lock(&self.store).set_value(KEY, &secret).map_err(storage)
    }
}

pub(crate) fn random<const N: usize>() -> Result<[u8; N], Failure> {
    let mut bytes = [0; N];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut random| random.read_exact(&mut bytes))
        .map_err(|error| refused(format!("This computer gives no random numbers: {error}.")))?;
    Ok(bytes)
}

fn hash(password: &str, salt: &[u8], rounds: u32) -> [u8; 32] {
    let mut hash = [0; 32];
    pbkdf2_hmac::<Sha256>(password.as_bytes(), salt, rounds, &mut hash);
    hash
}

fn refused(message: String) -> Failure {
    Failure {
        code: ErrorCode::BadRequest,
        message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_password_locks_and_guesses_are_slowed_down() {
        let store = Arc::new(Mutex::new(Store::in_memory().unwrap()));
        let app = AppLock::with(store.clone(), Duration::from_secs(60));
        assert_eq!(app.minutes().unwrap(), None);
        app.unlock("anything").unwrap();
        assert!(app.set(None, Some("abc"), 5).is_err());
        assert!(app.set(None, None, 5).is_err());
        app.set(None, Some("pear"), 5).unwrap();
        assert_eq!(app.minutes().unwrap(), Some(5));

        // A change needs the present password, also when only the time changes.
        assert!(app.set(None, Some("plum"), 5).is_err());
        app.set(Some("pear"), None, 15).unwrap();
        assert_eq!(app.minutes().unwrap(), Some(15));
        app.unlock("pear").unwrap();
        for _ in 0..TRIES {
            assert!(app.unlock("guess").is_err());
        }
        assert!(app.unlock("pear").unwrap_err().message.contains("Too many"));
        let patient = AppLock::with(store, Duration::ZERO);
        patient.unlock("pear").unwrap();
        app.remove().unwrap();
        assert_eq!(app.minutes().unwrap(), None);
        app.unlock("").unwrap();
    }
}

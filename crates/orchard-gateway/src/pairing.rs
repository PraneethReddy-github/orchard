//! The short code that the person types on the phone to pair it.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use subtle::ConstantTimeEq;

use crate::error::{Error, random};

/// No I, O, 0 or 1. Exactly 32 symbols, so a random 5 bits pick one without bias.
const ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
const LENGTH: usize = 8;
/// The code has 32^8 = 2^40 (about 1.1e12) values. A hundred wrong guesses give an attacker who is
/// lucky a chance of 100 / 2^40 (about 1e-10) per code, while a person who mistypes still has room.
const ATTEMPTS: u8 = 100;

struct Active {
    code: [u8; LENGTH],
    expires: Instant,
    wrong: u8,
}

/// One active code at a time. Clones share it, so the desktop and the gateway see the same code.
#[derive(Clone)]
pub struct Pairing {
    lifetime: Duration,
    active: Arc<Mutex<Option<Active>>>,
}

impl Default for Pairing {
    fn default() -> Self {
        Self::with_lifetime(Duration::from_secs(300))
    }
}

impl Pairing {
    pub fn with_lifetime(lifetime: Duration) -> Self {
        Self {
            lifetime,
            active: Arc::default(),
        }
    }

    /// Replaces any earlier code.
    pub fn new_code(&self) -> Result<String, Error> {
        let mut code = random::<LENGTH>()?;
        for byte in &mut code {
            *byte = ALPHABET[usize::from(*byte & 31)];
        }
        *self.slot() = Some(Active {
            code,
            expires: Instant::now() + self.lifetime,
            wrong: 0,
        });
        Ok(code.iter().map(|&b| char::from(b)).collect())
    }

    /// True once for the right code. A wrong guess counts against the active code.
    pub(crate) fn redeem(&self, guess: &str) -> bool {
        let guess: Vec<u8> = guess
            .bytes()
            .filter(|b| !matches!(b, b' ' | b'-'))
            .map(|b| b.to_ascii_uppercase())
            .collect();
        let mut slot = self.slot();
        let Some(active) = slot.as_mut() else {
            return false;
        };
        let right = bool::from(active.code[..].ct_eq(&guess));
        let expired = Instant::now() >= active.expires;
        if right || expired {
            *slot = None;
            return right && !expired;
        }
        active.wrong += 1;
        if active.wrong >= ATTEMPTS {
            *slot = None;
        }
        false
    }

    fn slot(&self) -> std::sync::MutexGuard<'_, Option<Active>> {
        self.active.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_is_single_use_and_forgiving_about_case() {
        let pairing = Pairing::default();
        let code = pairing.new_code().unwrap();
        assert_eq!(code.len(), LENGTH);
        assert!(code.bytes().all(|b| ALPHABET.contains(&b)));
        assert!(pairing.redeem(&code.to_lowercase()));
        assert!(!pairing.redeem(&code));
    }

    #[test]
    fn a_hundred_wrong_guesses_void_the_code() {
        let pairing = Pairing::default();
        let code = pairing.new_code().unwrap();
        for _ in 0..ATTEMPTS - 1 {
            assert!(!pairing.redeem("AAAAAAAA"));
        }
        assert!(pairing.redeem(&code));
        let code = pairing.new_code().unwrap();
        for _ in 0..ATTEMPTS {
            assert!(!pairing.redeem("AAAAAAAA"));
        }
        assert!(!pairing.redeem(&code));
    }

    #[test]
    fn a_new_code_replaces_the_old_and_codes_expire() {
        let pairing = Pairing::default();
        let first = pairing.new_code().unwrap();
        let second = pairing.new_code().unwrap();
        assert!(first == second || !pairing.redeem(&first));
        let short = Pairing::with_lifetime(Duration::ZERO);
        let code = short.new_code().unwrap();
        assert!(!short.redeem(&code));
    }
}

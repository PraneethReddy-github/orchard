//! Updates from a folder, which count only with a valid signature.
//!
//! A build knows its key only if `ORCHARD_UPDATE_KEY` was set when it was made. Without one
//! there are no updates. Nothing is ever fetched from the network.

use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use orchard_core::product;
use ring::signature::{ED25519, UnparsedPublicKey};
use serde::Deserialize;
use sha2::{Digest, Sha256};

/// 32 bytes as hexadecimal digits.
pub const KEY: Option<&str> = option_env!("ORCHARD_UPDATE_KEY");
const LIST: &str = "orchard-update.json";
const MAX_LIST: u64 = 64 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum UpdateError {
    #[error("this build gets no updates, because it was made without a key for them")]
    Off,
    #[error("the list of the update is not signed by whoever made this program")]
    Signature,
    #[error("the list of the update cannot be understood")]
    List,
    #[error("version {0} is not newer than this one")]
    NotNewer(String),
    #[error("the update has no file for this kind of installation; use the package manager")]
    NoFile,
    #[error("the file of the update is damaged")]
    Damaged,
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
pub struct Update {
    pub version: String,
    /// The name of a file in the same folder.
    pub appimage: String,
    pub size: u64,
    pub sha256: String,
}

fn parts(version: &str) -> Option<[u64; 3]> {
    let mut parts = version.split('.').map(|part| part.parse().ok());
    let found = [parts.next()??, parts.next()??, parts.next()??];
    parts.next().is_none().then_some(found)
}

pub fn is_newer(version: &str, than: &str) -> bool {
    parts(version) > parts(than)
}

/// Reads the list and trusts nothing in it before the signature was checked.
pub fn look(folder: &Path, key: Option<&str>) -> Result<Update, UpdateError> {
    let key = hex::decode(key.ok_or(UpdateError::Off)?).map_err(|_| UpdateError::Signature)?;
    let read = |name: &str| {
        let mut text = Vec::new();
        File::open(folder.join(name))?
            .take(MAX_LIST)
            .read_to_end(&mut text)?;
        Ok::<_, UpdateError>(text)
    };
    let list = read(LIST)?;
    let signature = read(&format!("{LIST}.sig"))?;
    UnparsedPublicKey::new(&ED25519, key)
        .verify(&list, &signature)
        .map_err(|_| UpdateError::Signature)?;
    let update: Update = serde_json::from_slice(&list).map_err(|_| UpdateError::List)?;
    if update.appimage.contains('/') || parts(&update.version).is_none() {
        return Err(UpdateError::List);
    }
    // An old list with a good signature must not bring old mistakes back.
    if !is_newer(&update.version, product::VERSION) {
        return Err(UpdateError::NotNewer(update.version));
    }
    Ok(update)
}

/// Takes the place of the AppImage `image`. The old one stays next to it.
pub fn install(folder: &Path, update: &Update, image: &Path) -> Result<PathBuf, UpdateError> {
    let place = image.parent().ok_or(UpdateError::NoFile)?;
    let mut new = tempfile::NamedTempFile::new_in(place)?;
    let mut from = File::open(folder.join(&update.appimage))?.take(update.size + 1);
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 1 << 20];
    let mut size = 0;
    loop {
        let count = from.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        size += count as u64;
        hash.update(&buffer[..count]);
        new.write_all(&buffer[..count])?;
    }
    if size != update.size || !hex::encode(hash.finalize()).eq_ignore_ascii_case(&update.sha256) {
        return Err(UpdateError::Damaged);
    }
    new.as_file()
        .set_permissions(image.metadata()?.permissions())?;
    new.as_file().sync_all()?;
    let mut old = image.as_os_str().to_owned();
    old.push(".previous");
    let old = PathBuf::from(old);
    match std::fs::remove_file(&old) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
        _ => {}
    }
    std::fs::hard_link(image, &old).or_else(|_| std::fs::copy(image, &old).map(drop))?;
    new.persist(image).map_err(|error| error.error)?;
    Ok(old)
}

#[cfg(test)]
mod tests {
    use ring::signature::{Ed25519KeyPair, KeyPair};

    use super::*;

    /// The key exists only while the test runs.
    fn offer(folder: &Path, version: &str, contents: &[u8]) -> String {
        let random = ring::rand::SystemRandom::new();
        let pair = Ed25519KeyPair::generate_pkcs8(&random).unwrap();
        let pair = Ed25519KeyPair::from_pkcs8(pair.as_ref()).unwrap();
        let list = serde_json::json!({
            "version": version,
            "appimage": "new.AppImage",
            "size": contents.len(),
            "sha256": hex::encode(Sha256::digest(contents)),
        });
        let list = list.to_string();
        std::fs::write(folder.join("new.AppImage"), contents).unwrap();
        std::fs::write(folder.join(LIST), &list).unwrap();
        let signature = pair.sign(list.as_bytes());
        std::fs::write(folder.join(format!("{LIST}.sig")), signature).unwrap();
        hex::encode(pair.public_key())
    }

    #[test]
    fn a_signed_update_takes_the_place_and_keeps_the_old_one() {
        let (feed, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let key = offer(feed.path(), "999.0.0", b"newer");
        let image = home.path().join("Orchard.AppImage");
        std::fs::write(&image, "older").unwrap();
        let update = look(feed.path(), Some(&key)).unwrap();
        let old = install(feed.path(), &update, &image).unwrap();
        assert_eq!(std::fs::read(&image).unwrap(), b"newer");
        assert_eq!(std::fs::read(old).unwrap(), b"older");
        assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 2);
    }

    #[test]
    fn everything_else_is_refused_and_changes_nothing() {
        let (feed, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let image = home.path().join("Orchard.AppImage");
        std::fs::write(&image, "older").unwrap();
        let key = offer(feed.path(), "999.0.0", b"newer");
        assert!(matches!(look(feed.path(), None), Err(UpdateError::Off)));
        let other = offer(home.path(), "999.0.0", b"newer");
        let wrong = look(feed.path(), Some(&other));
        assert!(matches!(wrong, Err(UpdateError::Signature)));
        let update = look(feed.path(), Some(&key)).unwrap();
        for bad in [&b"newes"[..], b"newer and longer", b""] {
            std::fs::write(feed.path().join("new.AppImage"), bad).unwrap();
            let done = install(feed.path(), &update, &image);
            assert!(matches!(done, Err(UpdateError::Damaged)));
        }
        assert_eq!(std::fs::read(&image).unwrap(), b"older");
        let list = std::fs::read_to_string(feed.path().join(LIST)).unwrap();
        std::fs::write(feed.path().join(LIST), list.replace("999", "998")).unwrap();
        let changed = look(feed.path(), Some(&key));
        assert!(matches!(changed, Err(UpdateError::Signature)));
        let key = offer(feed.path(), product::VERSION, b"same");
        let same = look(feed.path(), Some(&key));
        assert!(matches!(same, Err(UpdateError::NotNewer(_))));
    }
}

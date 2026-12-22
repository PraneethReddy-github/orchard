//! The documents that apps share. The only part of a device that is ever written to.

use std::ops::ControlFlow;

use idevice::afc::AfcClient;
use idevice::afc::opcode::{AfcFopenMode, AfcOpcode};
use idevice::house_arrest::HouseArrestClient;
use idevice::installation_proxy::InstallationProxyClient;
use idevice::{IdeviceError, IdeviceService};
use orchard_core::device::SharingApp;
use orchard_core::source::{Folder, Meta, Source, SourceError};
use plist::Value;
use tokio::runtime::Handle;

use crate::UsbBus;
use crate::media::{CHUNK, DeviceMedia, answer, open};

/// The device shows an app's documents under this name and refuses everything beside it.
const DOCUMENTS: &str = "/Documents";

pub struct AppDocuments {
    files: DeviceMedia,
    writing: Option<([u8; 8], String)>,
}

impl UsbBus {
    pub(crate) async fn sharing_apps(&self, udid: &str) -> Result<Vec<SharingApp>, SourceError> {
        let ask = async {
            let provider = self.provider(udid).await?;
            let mut service = InstallationProxyClient::connect(&provider).await?;
            service.get_apps(Some("Any"), None).await
        };
        let mut apps: Vec<SharingApp> = answer(ask)
            .await?
            .into_iter()
            .filter_map(|(id, facts)| sharing(id, &facts))
            .collect();
        apps.sort_by_cached_key(|app| (app.name.to_lowercase(), app.id.clone()));
        Ok(apps)
    }

    /// The device must already trust this computer.
    pub async fn open_documents(&self, udid: &str, app: &str) -> Result<AppDocuments, SourceError> {
        let connect = async {
            let provider = self.provider(udid).await?;
            let service = HouseArrestClient::connect(&provider).await?;
            service.vend_documents(app).await
        };
        let client = answer(async {
            match connect.await {
                Err(IdeviceError::UnexpectedResponse(_)) => Ok(None),
                other => other.map(Some),
            }
        })
        .await?
        .ok_or_else(|| SourceError::Failed("this app does not share its documents".into()))?;
        Ok(AppDocuments {
            files: DeviceMedia {
                client,
                runtime: Handle::current(),
                root: DOCUMENTS,
            },
            writing: None,
        })
    }
}

pub(crate) fn sharing(id: String, facts: &Value) -> Option<SharingApp> {
    let facts = facts.as_dictionary()?;
    let shares = match facts.get("UIFileSharingEnabled")? {
        Value::Boolean(on) => *on,
        Value::String(text) => matches!(text.to_lowercase().as_str(), "yes" | "true" | "1"),
        Value::Integer(number) => number.as_signed() == Some(1),
        _ => false,
    };
    let name = ["CFBundleDisplayName", "CFBundleName"]
        .iter()
        .find_map(|key| facts.get(key)?.as_string())
        .filter(|name| !name.is_empty())
        .unwrap_or(&id)
        .to_owned();
    shares.then_some(SharingApp { id, name })
}

impl Source for AppDocuments {
    fn list(&mut self, folder: &str) -> Result<Vec<String>, SourceError> {
        self.files.list(folder)
    }

    fn stat(&mut self, path: &str) -> Result<Meta, SourceError> {
        self.files.stat(path)
    }

    fn read(
        &mut self,
        path: &str,
        offset: u64,
        sink: &mut dyn FnMut(&[u8]) -> ControlFlow<()>,
    ) -> Result<(), SourceError> {
        self.files.read(path, offset, sink)
    }
}

impl AppDocuments {
    /// Waits for one request. A path without a name is the documents folder itself, which
    /// belongs to the app and is never renamed or removed.
    fn change<T>(
        &mut self,
        path: &str,
        work: impl AsyncFnOnce(&mut AfcClient, String) -> Result<T, IdeviceError>,
    ) -> Result<T, SourceError> {
        if path.is_empty() || !orchard_core::source::is_safe(path) {
            return Err(SourceError::Denied);
        }
        let path = self.files.absolute(path);
        let DeviceMedia {
            client, runtime, ..
        } = &mut self.files;
        runtime.block_on(answer(work(client, path)))
    }

    fn absent(&mut self, path: &str) -> Result<(), SourceError> {
        match self.files.stat(path) {
            Err(SourceError::NotFound) => Ok(()),
            Ok(_) | Err(SourceError::Denied) => Err(SourceError::Exists),
            Err(error) => Err(error),
        }
    }
}

impl Folder for AppDocuments {
    fn make_folder(&mut self, path: &str) -> Result<(), SourceError> {
        // The device reports success for a folder that is there already.
        self.absent(path)?;
        self.change(path, async |client, path| client.mk_dir(path).await)
    }

    fn create(&mut self, path: &str) -> Result<(), SourceError> {
        self.absent(path)?;
        if path.is_empty() || !orchard_core::source::is_safe(path) {
            return Err(SourceError::Denied);
        }
        let path = self.files.absolute(path);
        let DeviceMedia {
            client, runtime, ..
        } = &mut self.files;
        let file = runtime.block_on(open(client, AfcFopenMode::WrOnly, &path))?;
        self.writing = Some((file, path));
        Ok(())
    }

    fn append(&mut self, bytes: &[u8]) -> Result<(), SourceError> {
        let (file, _) = self.writing.as_ref().ok_or(SourceError::NotFound)?;
        let DeviceMedia {
            client, runtime, ..
        } = &mut self.files;
        for chunk in bytes.chunks(CHUNK as usize) {
            let write = client.send_op(AfcOpcode::Write, file.to_vec(), chunk.to_vec());
            runtime.block_on(answer(write))?;
        }
        Ok(())
    }

    fn finish(&mut self, modified_ns: i64) -> Result<(), SourceError> {
        let (file, path) = self.writing.take().ok_or(SourceError::NotFound)?;
        let DeviceMedia {
            client, runtime, ..
        } = &mut self.files;
        let close = client.send_op(AfcOpcode::FileClose, file.to_vec(), Vec::new());
        runtime.block_on(answer(close))?;
        if let Ok(modified) = u64::try_from(modified_ns)
            && modified > 0
        {
            match runtime.block_on(answer(client.set_file_time(path, modified))) {
                Err(error) if error.ends_session() => return Err(error),
                // The file is whole without its old date.
                _ => {}
            }
        }
        Ok(())
    }

    /// shortcut: the device replaces without asking, so an app that creates the same name
    /// between these two requests loses that file. AFC offers nothing better.
    fn rename(&mut self, from: &str, to: &str) -> Result<(), SourceError> {
        if to.is_empty() || !orchard_core::source::is_safe(to) {
            return Err(SourceError::Denied);
        }
        self.absent(to)?;
        let to = self.files.absolute(to);
        self.change(from, async |client, from| client.rename(from, to).await)
    }

    fn remove(&mut self, path: &str) -> Result<(), SourceError> {
        self.change(path, async |client, path| client.remove_all(path).await)
    }
}

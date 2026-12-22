//! Reads files of a trusted device over AFC. Only reading operations are used here.

use std::ops::ControlFlow;
use std::time::Duration;

use idevice::afc::opcode::{AfcFopenMode, AfcOpcode};
use idevice::afc::{AfcClient, errors::AfcError};
use idevice::{IdeviceError, IdeviceService};
use orchard_core::source::{Meta, Source, SourceError};
use tokio::runtime::Handle;
use tokio::time::timeout;

use crate::UsbBus;

/// Longest wait for one answer. A pulled cable can otherwise block for minutes.
const ANSWER: Duration = Duration::from_secs(30);
pub(crate) const CHUNK: u64 = 1024 * 1024;

/// One AFC session. Requests never overlap, because the device serves them in turn.
///
/// Its methods block, so it belongs on a blocking thread, never on a runtime worker.
pub struct DeviceMedia {
    pub(crate) client: AfcClient,
    pub(crate) runtime: Handle,
    /// Folder of the session that paths start in.
    pub(crate) root: &'static str,
}

impl UsbBus {
    /// Opens a session. The device must already trust this computer.
    pub async fn open_media(&self, udid: &str) -> Result<DeviceMedia, SourceError> {
        let connect = async {
            let provider = self.provider(udid).await?;
            AfcClient::connect(&provider).await
        };
        Ok(DeviceMedia {
            client: answer(connect).await?,
            runtime: Handle::current(),
            root: "",
        })
    }
}

impl Source for DeviceMedia {
    fn list(&mut self, folder: &str) -> Result<Vec<String>, SourceError> {
        let folder = self.absolute(folder);
        let names = self
            .runtime
            .block_on(answer(self.client.list_dir(folder)))?;
        Ok(names
            .into_iter()
            .filter(|name| !matches!(name.as_str(), "" | "." | ".."))
            .collect())
    }

    fn stat(&mut self, path: &str) -> Result<Meta, SourceError> {
        let path = self.absolute(path);
        let info = self
            .runtime
            .block_on(answer(self.client.get_file_info(path)))?;
        match info.st_ifmt.as_str() {
            "S_IFREG" | "S_IFDIR" => Ok(Meta {
                size: info.size as u64,
                modified_ns: info.modified.and_utc().timestamp_nanos_opt().unwrap_or(0),
                is_dir: info.st_ifmt == "S_IFDIR",
            }),
            _ => Err(SourceError::Denied),
        }
    }

    fn read(
        &mut self,
        path: &str,
        offset: u64,
        sink: &mut dyn FnMut(&[u8]) -> ControlFlow<()>,
    ) -> Result<(), SourceError> {
        // The library's own file type reports the path on standard output, or panics in
        // debug builds, when a cable is pulled before it is closed. Plain requests do not.
        let path = self.absolute(path);
        let Self {
            client, runtime, ..
        } = self;
        // One wait for each request, because the sink may wait for another session itself.
        let file = runtime.block_on(open(client, AfcFopenMode::RdOnly, &path))?;
        let mut stream = || {
            if offset > 0 {
                let from_start = 0u64.to_le_bytes();
                let seek = [file, from_start, offset.to_le_bytes()].concat();
                let seek = client.send_op(AfcOpcode::FileSeek, seek, Vec::new());
                runtime.block_on(answer(seek))?;
                // A seek that did nothing would mix two parts of the file unnoticed.
                let tell = client.send_op(AfcOpcode::FileTell, file.to_vec(), Vec::new());
                let at = runtime.block_on(answer(tell))?.header_payload;
                if at.first_chunk() != Some(&offset.to_le_bytes()) {
                    return Err(SourceError::Failed("the file position was not set".into()));
                }
            }
            loop {
                let read = [file, CHUNK.to_le_bytes()].concat();
                let read = client.send_op(AfcOpcode::Read, read, Vec::new());
                let data = runtime.block_on(answer(read))?.payload;
                if data.is_empty() || sink(&data).is_break() {
                    return Ok(());
                }
            }
        };
        let result = stream();
        // The read decides the outcome. A dead session cannot close anything.
        if !matches!(&result, Err(error) if SourceError::ends_session(error)) {
            let close = client.send_op(AfcOpcode::FileClose, file.to_vec(), Vec::new());
            let _ = runtime.block_on(answer(close));
        }
        result
    }
}

impl DeviceMedia {
    pub(crate) fn absolute(&self, path: &str) -> String {
        if path.is_empty() && !self.root.is_empty() {
            return self.root.into();
        }
        format!("{}/{path}", self.root)
    }
}

pub(crate) async fn open(
    client: &mut AfcClient,
    mode: AfcFopenMode,
    path: &str,
) -> Result<[u8; 8], SourceError> {
    let mut open = (mode as u64).to_le_bytes().to_vec();
    open.extend(path.as_bytes());
    let opened = answer(client.send_op(AfcOpcode::FileOpen, open, Vec::new())).await?;
    opened
        .header_payload
        .first_chunk()
        .copied()
        .ok_or_else(|| SourceError::Failed("no file handle was returned".into()))
}

pub(crate) async fn answer<T>(
    work: impl Future<Output = Result<T, IdeviceError>>,
) -> Result<T, SourceError> {
    // A late answer would be mistaken for the next one, so a timeout ends the session.
    match timeout(ANSWER, work).await {
        Ok(result) => result.map_err(refused),
        Err(_) => Err(SourceError::Gone),
    }
}

fn refused(error: IdeviceError) -> SourceError {
    match error {
        IdeviceError::Afc(AfcError::ObjectNotFound) => SourceError::NotFound,
        IdeviceError::Afc(AfcError::PermDenied) => SourceError::Denied,
        IdeviceError::Afc(AfcError::ObjectExists) => SourceError::Exists,
        IdeviceError::Afc(AfcError::NoSpaceLeft) => SourceError::Full,
        IdeviceError::Afc(
            AfcError::MuxError | AfcError::ServiceNotConnected | AfcError::OpTimeout,
        )
        | IdeviceError::Socket(_)
        | IdeviceError::Usbmuxd(_)
        | IdeviceError::DeviceNotFound
        | IdeviceError::Timeout => SourceError::Gone,
        IdeviceError::PasswordProtected | IdeviceError::DeviceLocked => SourceError::Locked,
        other => SourceError::Failed(other.to_string()),
    }
}

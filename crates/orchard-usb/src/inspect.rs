//! Looks at the apps, the log and the crash reports of a trusted device, and at its screen.

use std::ops::ControlFlow;
use std::time::Duration;

use idevice::crashreportcopymobile::{CrashReportCopyMobileClient, flush_reports};
use idevice::installation_proxy::InstallationProxyClient;
use idevice::lockdown::LockdownClient;
use idevice::provider::IdeviceProvider;
use idevice::screenshotr::ScreenshotService;
use idevice::syslog_relay::SyslogRelayClient;
use idevice::{IdeviceError, IdeviceService};
use orchard_core::inspect::InstalledApp;
use orchard_core::source::SourceError;
use plist::Value;
use tokio::runtime::Handle;
use tokio::time::{Instant, timeout_at};

use crate::UsbBus;
use crate::apps::sharing;
use crate::media::{DeviceMedia, answer};

impl UsbBus {
    pub(crate) async fn all_apps(&self, udid: &str) -> Result<Vec<InstalledApp>, SourceError> {
        let ask = async {
            let provider = self.provider(udid).await?;
            let mut service = InstallationProxyClient::connect(&provider).await?;
            service.get_apps(Some("Any"), None).await
        };
        let found = answer(ask).await?;
        let mut apps: Vec<_> = found
            .into_iter()
            .filter_map(|(id, facts)| described(id, &facts))
            .collect();
        apps.sort_by_cached_key(|app| (app.name.to_lowercase(), app.id.clone()));
        Ok(apps)
    }

    /// `None` for devices that do not know this mode.
    pub(crate) async fn is_for_developers(&self, udid: &str) -> Result<Option<bool>, SourceError> {
        answer(async {
            let provider = self.provider(udid).await?;
            let mut lockdown = LockdownClient::connect(&provider).await?;
            lockdown
                .start_session(&provider.get_pairing_file().await?)
                .await?;
            let domain = Some("com.apple.security.mac.amfi");
            match lockdown
                .get_value(Some("DeveloperModeStatus"), domain)
                .await
            {
                Ok(value) => Ok(value.as_boolean()),
                Err(error @ (IdeviceError::Socket(_) | IdeviceError::Timeout)) => Err(error),
                Err(_) => Ok(None),
            }
        })
        .await
    }

    pub(crate) async fn open_reports(&self, udid: &str) -> Result<DeviceMedia, SourceError> {
        let client = answer(async {
            let provider = self.provider(udid).await?;
            // The device puts recent ones where they can be read. Older ones are there anyway.
            let _ = flush_reports(&provider).await;
            let service = CrashReportCopyMobileClient::connect(&provider).await?;
            Ok(service.to_afc_client())
        });
        Ok(DeviceMedia {
            client: client.await?,
            runtime: Handle::current(),
            root: "",
        })
    }

    pub(crate) async fn follow_log(
        &self,
        udid: &str,
        time: Duration,
        sink: &mut (dyn FnMut(String) -> ControlFlow<()> + Send),
    ) -> Result<(), SourceError> {
        let mut log = answer(async {
            let provider = self.provider(udid).await?;
            SyslogRelayClient::connect(&provider).await
        })
        .await?;
        let end = Instant::now() + time;
        // A quiet device is no failure, so only the end of the time ends this.
        while let Ok(line) = timeout_at(end, log.next()).await {
            let line = line.map_err(|_| SourceError::Gone)?;
            if sink(line).is_break() {
                break;
            }
        }
        Ok(())
    }

    /// `None` if the device offers none.
    pub(crate) async fn picture_of_screen(
        &self,
        udid: &str,
    ) -> Result<Option<Vec<u8>>, SourceError> {
        answer(async {
            let provider = self.provider(udid).await?;
            let mut service = match ScreenshotService::connect(&provider).await {
                Err(
                    IdeviceError::UnknownErrorType(_)
                    | IdeviceError::ServiceNotFound
                    | IdeviceError::DeveloperModeNotEnabled,
                ) => return Ok(None),
                other => other?,
            };
            service.take_screenshot().await.map(Some)
        })
        .await
    }
}

fn described(id: String, facts: &Value) -> Option<InstalledApp> {
    let about = facts.as_dictionary()?;
    let text = |key: &str| about.get(key).and_then(Value::as_string).map(str::to_owned);
    let name = text("CFBundleDisplayName")
        .filter(|name| !name.is_empty())
        .or_else(|| text("CFBundleName"));
    Some(InstalledApp {
        name: name
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| id.clone()),
        version: text("CFBundleShortVersionString").or_else(|| text("CFBundleVersion")),
        is_system: text("ApplicationType").is_none_or(|kind| kind != "User"),
        shares_documents: sharing(id.clone(), facts).is_some(),
        id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apps_are_described_with_what_they_tell() {
        let mut about = plist::Dictionary::new();
        let app = described("org.example".into(), &Value::Dictionary(about.clone())).unwrap();
        assert_eq!(
            (&*app.name, app.version, app.is_system),
            ("org.example", None, true)
        );
        about.insert("CFBundleDisplayName".into(), "Example".into());
        about.insert("CFBundleShortVersionString".into(), "2.1".into());
        about.insert("ApplicationType".into(), "User".into());
        about.insert("UIFileSharingEnabled".into(), true.into());
        let app = described("org.example".into(), &Value::Dictionary(about)).unwrap();
        assert_eq!(
            (&*app.name, app.version.as_deref()),
            ("Example", Some("2.1"))
        );
        assert!(app.shares_documents && !app.is_system);
    }
}

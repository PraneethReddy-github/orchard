//! Whether the screen is locked, and locking it, through whatever the desktop offers.

use std::time::Duration;

use ashpd::zbus;

const WAIT: Duration = Duration::from_secs(3);
/// Desktops that know neither the first nor their own are not covered.
const KEEPERS: [&str; 5] = [
    "org.freedesktop.ScreenSaver",
    "org.gnome.ScreenSaver",
    "org.cinnamon.ScreenSaver",
    "org.mate.ScreenSaver",
    "org.xfce.ScreenSaver",
];

async fn ask(bus: &zbus::Connection, name: &str, method: &str) -> Option<zbus::Message> {
    let path = format!("/{}", name.replace('.', "/"));
    let call = bus.call_method(Some(name), path.as_str(), Some(name), method, &());
    tokio::time::timeout(WAIT, call).await.ok()?.ok()
}

/// `None` if nobody can tell.
pub async fn is_locked() -> Option<bool> {
    let bus = zbus::Connection::session().await.ok()?;
    let mut known = None;
    for name in KEEPERS {
        if let Some(answer) = ask(&bus, name, "GetActive").await
            && let Ok(locked) = answer.body().deserialize::<bool>()
        {
            if locked {
                return Some(true);
            }
            known = Some(false);
        }
    }
    known
}

/// Says whether the screen is locked afterwards.
pub async fn lock_screen() -> bool {
    let Ok(bus) = zbus::Connection::session().await else {
        return false;
    };
    for name in KEEPERS {
        if ask(&bus, name, "Lock").await.is_none() {
            continue;
        }
        // Some answer before it is done.
        for _ in 0..20 {
            if is_locked().await == Some(true) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
    false
}

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use futures::future::join_all;
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinHandle;
use tokio::time::timeout;

use crate::api::{Shared, router};
use crate::backend::Backend;
use crate::config::Config;
use crate::error::Error;
use crate::limiter::Addresses;
use crate::replay::Replays;
use crate::serve::{Context, accept};
use crate::tls;

/// How long `stop` waits for requests that are still running.
const GRACE: Duration = Duration::from_secs(3);

pub struct Gateway;

/// A started gateway. Dropping it stops it at once.
pub struct Running {
    addresses: Vec<SocketAddr>,
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
    ended: watch::Receiver<()>,
}

impl Gateway {
    /// Binds every address and serves HTTPS. Fails without a usable certificate.
    pub async fn start(config: Config, backend: Arc<dyn Backend>) -> Result<Running, Error> {
        if config.bind.is_empty() {
            return Err(Error::NoAddress);
        }
        let (acceptor, live, seen) = tls::load(&config.certificate, &config.key).await?;
        let mut listeners = Vec::new();
        for &address in &config.bind {
            let bind = |source| Error::Bind { address, source };
            listeners.push(TcpListener::bind(address).await.map_err(bind)?);
        }
        let addresses = listeners
            .iter()
            .zip(&config.bind)
            .map(|(l, &address)| {
                l.local_addr()
                    .map_err(|source| Error::Bind { address, source })
            })
            .collect::<Result<Vec<_>, _>>()?;

        let limits = config.limits;
        let counted = Addresses::new(limits.connections, limits.per_address, limits.failures);
        let app = router(Arc::new(Shared {
            backend,
            pairing: config.pairing,
            limits: limits.clone(),
            addresses: counted.clone(),
            replays: Replays::default(),
            tickets: Default::default(),
            images: Semaphore::new(limits.image_buffers),
        }));
        let context = Arc::new(Context {
            acceptor,
            app,
            limits,
            addresses: counted,
        });

        let (stop, stopped) = watch::channel(false);
        let (ended_by, ended) = watch::channel(());
        let task = tokio::spawn(async move {
            let _ended_by = ended_by;
            let accepting = join_all(
                listeners
                    .into_iter()
                    .map(|l| accept(l, context.clone(), stopped.clone())),
            );
            let reloading = tls::reload(
                live,
                &config.certificate,
                &config.key,
                seen,
                config.reload_every,
            );
            tokio::select! {
                _ = accepting => {}
                () = reloading => {}
            }
        });
        Ok(Running {
            addresses,
            stop,
            task,
            ended,
        })
    }
}

impl Running {
    /// The addresses actually bound, in the order of the configuration.
    pub fn addresses(&self) -> &[SocketAddr] {
        &self.addresses
    }

    /// Resolves when the gateway has ended, whether stopped or not.
    pub async fn closed(&self) {
        let mut ended = self.ended.clone();
        while ended.changed().await.is_ok() {}
    }

    /// Lets running requests finish for a few seconds, then cuts them.
    pub async fn stop(mut self) {
        let _ = self.stop.send(true);
        if timeout(GRACE, &mut self.task).await.is_err() {
            self.task.abort();
            let _ = (&mut self.task).await;
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.task.abort();
    }
}

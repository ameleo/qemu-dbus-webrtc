// SPDX-License-Identifier: MPL-2.0

//! The renewal of the host's certificate, beside its connection to the broker: the certificate
//! in use stays valid for the last third of its validity, which leaves time to try again when
//! the broker's ACME server or the TPM fails, with the connection and its sessions untouched.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::Result;
use tokio::sync::{Notify, watch};
use tracing::{Instrument, info, warn};

use super::identity::Identity;
use super::{Settings, Validity};

/// How long after a try the renewal is tried again: doubled each time, up to the longest.
const RETRY_FIRST: Duration = Duration::from_secs(60);
const RETRY_LONGEST: Duration = Duration::from_secs(15 * 60);
/// The same while the host has no certificate that serves: it is not connected.
const RETRY_WITHOUT: Duration = Duration::from_secs(30);
/// The certificate is looked at again at least this often: the clock may be set meanwhile, or
/// the certificate got again by hand (`enroll`).
const LOOK_AGAIN: Duration = Duration::from_secs(3600);

/// Renew the certificate of `identity` when it is due, until the server stops. `renewed` tells
/// each time a new one is on the disk.
pub async fn keep(
    settings: Settings,
    identity: Arc<Identity>,
    renewed: watch::Sender<()>,
    stopping: watch::Receiver<bool>,
) {
    let enroll = || {
        let (settings, mut stopping) = (settings.clone(), stopping.clone());
        async move {
            // The TPM's calls block, seconds for some: off the async threads. The server's stop
            // waits for those threads, so it ends the enrollment too.
            let runtime = tokio::runtime::Handle::current();
            let enroll = async move {
                tokio::select! {
                    enrolled = super::enroll(&settings) => enrolled,
                    _ = stopping.wait_for(|stopping| *stopping) => {
                        anyhow::bail!("the server stops")
                    }
                }
            };
            let enroll = enroll.in_current_span();
            tokio::task::spawn_blocking(move || runtime.block_on(enroll)).await?
        }
    };
    run(
        || identity.validity(),
        SystemTime::now,
        &identity.no_longer_serves,
        enroll,
        renewed,
    )
    .await
}

/// `enroll` whenever the certificate, as `look` finds it, is due at `now`, and again after each
/// failure. `look_now` wakes it before its next look.
async fn run<F: Future<Output = Result<()>>>(
    look: impl Fn() -> Option<Validity>,
    now: impl Fn() -> SystemTime,
    look_now: &Notify,
    enroll: impl Fn() -> F,
    renewed: watch::Sender<()>,
) {
    let mut wait = RETRY_FIRST;
    let mut known = look();
    loop {
        let certificate = look();
        let left = certificate
            .and_then(|validity| validity.renew_at().duration_since(now()).ok())
            .unwrap_or_default();
        if !left.is_zero() {
            // Got by hand meanwhile.
            if certificate != known {
                known = certificate;
                renewed.send_replace(());
            }
            wait = RETRY_FIRST;
            tokio::select! {
                () = tokio::time::sleep(left.min(LOOK_AGAIN)) => {}
                () = look_now.notified() => {}
            }
            continue;
        }
        info!("renewing the host's certificate");
        let retry_in = match enroll().await {
            Ok(()) => {
                known = look();
                renewed.send_replace(());
                if known.is_some_and(|validity| validity.renew_at() <= now()) {
                    warn!(
                        "the host's new certificate is due for renewal already: is the clock right?"
                    );
                }
                wait
            }
            Err(e) => {
                let serves = certificate.is_some_and(|validity| now() < validity.to);
                let retry_in = if serves { wait } else { RETRY_WITHOUT };
                warn!(error = %format!("{e:#}"), ?retry_in, "the host's certificate not renewed");
                retry_in
            }
        };
        tokio::time::sleep(retry_in).await;
        if retry_in == wait {
            wait = (wait * 2).min(RETRY_LONGEST);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tokio::time::Instant;

    const MINUTE: Duration = Duration::from_secs(60);
    const DAY: Duration = Duration::from_secs(86_400);

    /// A run against a certificate of 3 days, the first one from the start, and a server that
    /// answers from the `works`th try on.
    struct Bench {
        start: Instant,
        certificate: Arc<Mutex<Option<Validity>>>,
        look_now: Arc<Notify>,
        /// When each try was, in seconds since the start.
        tries: Arc<Mutex<Vec<u64>>>,
        renewed: watch::Receiver<()>,
    }

    /// The clock, started at the epoch.
    fn clock(start: Instant) -> SystemTime {
        SystemTime::UNIX_EPOCH + start.elapsed()
    }

    fn from(from: SystemTime) -> Option<Validity> {
        Some(Validity {
            from,
            to: from + 3 * DAY,
        })
    }

    fn bench(works: usize, ahead: Duration) -> Bench {
        let start = Instant::now();
        let certificate = Arc::new(Mutex::new(from(clock(start))));
        let look_now = Arc::new(Notify::new());
        let tries = Arc::new(Mutex::new(Vec::new()));
        let (renewed_tx, renewed) = watch::channel(());
        let bench = Bench {
            start,
            certificate: certificate.clone(),
            look_now: look_now.clone(),
            tries: tries.clone(),
            renewed,
        };
        tokio::spawn(async move {
            let look = || *certificate.lock().unwrap();
            let enroll = || {
                let mut tries = tries.lock().unwrap();
                tries.push(start.elapsed().as_secs());
                let done = tries.len() >= works;
                if done {
                    *certificate.lock().unwrap() = from(clock(start));
                }
                async move {
                    anyhow::ensure!(done, "the ACME server is away");
                    Ok(())
                }
            };
            let now = || clock(start) + ahead;
            run(look, now, &look_now, enroll, renewed_tx).await;
        });
        bench
    }

    impl Bench {
        /// The tries, in minutes since `since`.
        fn tries(&self, since: Duration) -> Vec<u64> {
            let tries = self.tries.lock().unwrap();
            tries.iter().map(|at| (at - since.as_secs()) / 60).collect()
        }
    }

    /// The renewal waits until it is due, is tried again after each failure, less and less
    /// often, tells when it is done, then waits for the next one.
    #[tokio::test(start_paused = true)]
    async fn failures_are_tried_again() {
        let mut bench = bench(7, Duration::ZERO);
        bench.renewed.changed().await.unwrap();
        // 1, 2, 4, 8, then 15 minutes apart.
        assert_eq!(bench.tries(2 * DAY), [0, 1, 3, 7, 15, 30, 45]);
        tokio::time::sleep(DAY).await;
        assert_eq!(bench.tries(2 * DAY).len(), 7);
        tokio::time::sleep(DAY + MINUTE).await;
        assert_eq!(bench.tries(2 * DAY).len(), 8);
    }

    /// Without a certificate that serves, the host is not connected: tried at once, and often.
    #[tokio::test(start_paused = true)]
    async fn no_certificate_that_serves() {
        let mut bench = bench(41, Duration::ZERO);
        tokio::time::sleep(MINUTE).await;
        *bench.certificate.lock().unwrap() = None;
        bench.look_now.notify_one();
        bench.renewed.changed().await.unwrap();
        assert_eq!(bench.start.elapsed().as_secs(), 60 + 40 * 30);
    }

    /// A certificate got by hand is told as well, once.
    #[tokio::test(start_paused = true)]
    async fn a_certificate_got_by_hand() {
        let mut bench = bench(1, Duration::ZERO);
        tokio::time::sleep(DAY).await;
        assert!(!bench.renewed.has_changed().unwrap());
        *bench.certificate.lock().unwrap() = from(clock(bench.start));
        tokio::time::sleep(LOOK_AGAIN).await;
        assert!(bench.renewed.has_changed().unwrap());
        bench.renewed.mark_unchanged();
        tokio::time::sleep(DAY).await;
        assert!(!bench.renewed.has_changed().unwrap());
        assert!(bench.tries(Duration::ZERO).is_empty());
    }

    /// A clock far ahead makes each new certificate due: got less and less often.
    #[tokio::test(start_paused = true)]
    async fn a_clock_far_ahead() {
        let bench = bench(1, 5 * DAY);
        tokio::time::sleep(50 * MINUTE).await;
        assert_eq!(bench.tries(Duration::ZERO), [0, 1, 3, 7, 15, 30, 45]);
    }
}

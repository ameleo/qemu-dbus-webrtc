// SPDX-License-Identifier: MPL-2.0

//! The host's TLS client identity to its broker: the certificate the broker's ACME server issued
//! it (`host.pem`), and its key: in the TPM, which signs through a thread of its own (the TPM's
//! context does not move between threads), or in a file for a host without one.
//!
//! Both are read again for each connection, so that the next one takes a renewed certificate.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::SystemTime;

use anyhow::{Context, Result, anyhow, bail, ensure};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::sign::{CertifiedKey, Signer, SigningKey};
use rustls::{SignatureAlgorithm, SignatureScheme};
use tokio::sync::Notify;
use tracing::warn;

use super::tpm::{Blobs, Tpm};
use super::{Settings, Validity};

pub struct Identity {
    state: PathBuf,
    tpm: Option<TpmWorker>,
    /// The key the TPM did not load, by its blobs: it was cleared since, or it failed.
    refused: Mutex<Option<Vec<u8>>>,
    /// Told when the TPM refuses a key: the certificate no longer serves.
    pub no_longer_serves: Notify,
}

impl Identity {
    /// The identity of `settings`: with a TPM, its thread starts now.
    pub fn new(settings: &Settings) -> Result<Identity> {
        let tpm = match &settings.tpm {
            Some(tcti) => Some(TpmWorker::start(tcti)?),
            None => None,
        };
        Ok(Identity {
            state: settings.state.clone(),
            tpm,
            refused: Mutex::default(),
            no_longer_serves: Notify::new(),
        })
    }

    /// The certificate and its chain, when it holds, and the key, as the files say now: an error
    /// when they are not each other's. They are two files, and a renewal cut short may have
    /// replaced only one: every handshake would fail until the next one.
    fn stored(&self) -> Result<(Vec<CertificateDer<'static>>, Validity, Stored)> {
        let path = self.state.join("host.pem");
        let pem = std::fs::read(&path).with_context(|| {
            format!(
                "{}: no certificate yet (qemu-dbus-webrtc enroll)",
                path.display()
            )
        })?;
        let chain = certificates(&pem)?;
        let leaf = chain.first().context("an empty certificate file")?;
        let (_, certificate) = x509_parser::parse_x509_certificate(leaf)?;
        let certified = certificate.public_key();
        let (key, same) = match &self.tpm {
            Some(_) => {
                let blobs = std::fs::read(self.state.join("host-key.blobs"))
                    .context("the host's key in the TPM")?;
                let point = Tpm::point(&Blobs::from_bytes(&blobs)?.public)?;
                (
                    Stored::Tpm(blobs),
                    certified.subject_public_key.data == point,
                )
            }
            None => {
                let pkcs8 =
                    std::fs::read(self.state.join("host-key.pk8")).context("the host's key")?;
                let key = rustls::crypto::aws_lc_rs::sign::any_ecdsa_type(&PrivateKeyDer::Pkcs8(
                    PrivatePkcs8KeyDer::from(pkcs8),
                ))
                .map_err(|e| anyhow!("the host's key: {e}"))?;
                let same = key
                    .public_key()
                    .is_some_and(|key| key.as_ref() == certified.raw);
                (Stored::File(key), same)
            }
        };
        ensure!(same, "the host's certificate is not its key's");
        let validity = Validity::of(&certificate)?;
        Ok((chain, validity, key))
    }

    /// The certificate, its chain, and the key, as they are now; and when the certificate ends.
    pub fn certified_key(&self) -> Result<(Arc<CertifiedKey>, SystemTime)> {
        let (chain, validity, key) = self.stored()?;
        let key = match (key, &self.tpm) {
            (Stored::File(key), _) => key,
            (Stored::Tpm(blobs), Some(tpm)) => {
                let loaded = tpm.load(blobs.clone());
                self.loaded(blobs, loaded.is_ok());
                loaded.context("loading the host's key in the TPM")?;
                Arc::new(TpmKey(tpm.clone()))
            }
            (Stored::Tpm(_), None) => bail!("the host's key is in a TPM"),
        };
        Ok((Arc::new(CertifiedKey::new(chain, key)), validity.to))
    }

    /// Notes whether the TPM loaded the key of `blobs`.
    fn loaded(&self, blobs: Vec<u8>, loaded: bool) {
        let refused = (!loaded).then_some(blobs);
        let mut noted = self.refused.lock().unwrap_or_else(PoisonError::into_inner);
        if refused.is_some() && *noted != refused {
            self.no_longer_serves.notify_one();
        }
        *noted = refused;
    }

    /// When the certificate holds; none if there is none, or it does not serve: it is not its
    /// key's, or the TPM did not load that key.
    pub fn validity(&self) -> Option<Validity> {
        let serves = || {
            let (_, validity, key) = self.stored()?;
            if let Stored::Tpm(blobs) = key {
                let refused = self.refused.lock().unwrap_or_else(PoisonError::into_inner);
                ensure!(
                    refused.as_ref() != Some(&blobs),
                    "the TPM did not load its key"
                );
            }
            Ok(validity)
        };
        serves()
            .inspect_err(|e| {
                warn!(error = %format!("{e:#}"), "the host's certificate: to get again");
            })
            .ok()
    }
}

/// The host's key as it is kept: its blobs in the TPM, or itself.
enum Stored {
    Tpm(Vec<u8>),
    File(Arc<dyn SigningKey>),
}

/// The certificates of a PEM file, in order.
fn certificates(pem: &[u8]) -> Result<Vec<CertificateDer<'static>>> {
    use rustls::pki_types::pem::PemObject;
    let chain = CertificateDer::pem_slice_iter(pem).collect::<Result<Vec<_>, _>>()?;
    if chain.is_empty() {
        bail!("no certificate");
    }
    Ok(chain)
}

/// What the TPM's thread is asked.
enum Job {
    /// Loads the host's key from its blobs, unless it is the one loaded.
    Load(Vec<u8>, mpsc::Sender<Result<()>>),
    /// An ECDSA signature of a SHA-256 digest by the loaded key: r and s.
    Sign([u8; 32], mpsc::Sender<Result<([u8; 32], [u8; 32])>>),
}

/// The thread that holds the TPM's context and the host's key loaded in it.
#[derive(Clone)]
struct TpmWorker {
    jobs: mpsc::Sender<Job>,
}

impl std::fmt::Debug for TpmWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TpmWorker")
    }
}

impl TpmWorker {
    fn start(tcti: &str) -> Result<TpmWorker> {
        let (jobs, received) = mpsc::channel::<Job>();
        let (ready, opened) = mpsc::channel();
        let tcti = tcti.to_owned();
        std::thread::Builder::new()
            .name("tpm".into())
            .spawn(move || {
                let mut tpm = match Tpm::open(&tcti) {
                    Ok(tpm) => {
                        let _ = ready.send(Ok(()));
                        tpm
                    }
                    Err(e) => {
                        let _ = ready.send(Err(e));
                        return;
                    }
                };
                let mut loaded: Option<(Vec<u8>, tss_esapi::handles::KeyHandle)> = None;
                for job in received {
                    match job {
                        Job::Load(blobs, answer) => {
                            if loaded.as_ref().is_some_and(|(kept, _)| *kept == blobs) {
                                let _ = answer.send(Ok(()));
                                continue;
                            }
                            if let Some((_, handle)) = loaded.take() {
                                tpm.flush(handle);
                            }
                            let mut load = || -> Result<tss_esapi::handles::KeyHandle> {
                                let key = Blobs::from_bytes(&blobs)?;
                                let srk = tpm.srk()?;
                                let handle = tpm.load(srk, &key);
                                tpm.flush(srk);
                                handle
                            };
                            let result = load().map(|handle| loaded = Some((blobs, handle)));
                            let _ = answer.send(result);
                        }
                        Job::Sign(digest, answer) => {
                            let result = match &loaded {
                                Some((_, handle)) => tpm.sign(*handle, &digest),
                                None => Err(anyhow!("no key loaded in the TPM")),
                            };
                            let _ = answer.send(result);
                        }
                    }
                }
                if let Some((_, handle)) = loaded {
                    tpm.flush(handle);
                }
            })?;
        opened.recv().context("the TPM's thread")??;
        Ok(TpmWorker { jobs })
    }

    fn load(&self, blobs: Vec<u8>) -> Result<()> {
        let (answer, result) = mpsc::channel();
        self.jobs
            .send(Job::Load(blobs, answer))
            .map_err(|_| anyhow!("the TPM's thread ended"))?;
        result
            .recv()
            .map_err(|_| anyhow!("the TPM's thread ended"))?
    }

    fn sign(&self, digest: [u8; 32]) -> Result<([u8; 32], [u8; 32])> {
        let (answer, result) = mpsc::channel();
        self.jobs
            .send(Job::Sign(digest, answer))
            .map_err(|_| anyhow!("the TPM's thread ended"))?;
        result
            .recv()
            .map_err(|_| anyhow!("the TPM's thread ended"))?
    }
}

/// The host's key in the TPM, as rustls signs with it: ECDSA P-256 with SHA-256.
#[derive(Debug, Clone)]
struct TpmKey(TpmWorker);

impl SigningKey for TpmKey {
    fn choose_scheme(&self, offered: &[SignatureScheme]) -> Option<Box<dyn Signer>> {
        offered
            .contains(&SignatureScheme::ECDSA_NISTP256_SHA256)
            .then(|| Box::new(self.clone()) as Box<dyn Signer>)
    }

    fn algorithm(&self) -> SignatureAlgorithm {
        SignatureAlgorithm::ECDSA
    }
}

impl Signer for TpmKey {
    /// An ECDSA-Sig-Value in DER, as TLS carries it (RFC 8446 4.2.3).
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, rustls::Error> {
        let digest: [u8; 32] = ring::digest::digest(&ring::digest::SHA256, message)
            .as_ref()
            .try_into()
            .expect("32 bytes");
        let (r, s) = self
            .0
            .sign(digest)
            .map_err(|e| rustls::Error::General(format!("the TPM's signature: {e:#}")))?;
        Ok(super::csr::ecdsa_signature(&r, &s))
    }

    fn scheme(&self) -> SignatureScheme {
        SignatureScheme::ECDSA_NISTP256_SHA256
    }
}

/// Always this certificate and key, for the broker.
#[derive(Debug)]
pub struct Resolver(pub Arc<CertifiedKey>);

impl rustls::client::ResolvesClientCert for Resolver {
    fn resolve(&self, _hints: &[&[u8]], schemes: &[SignatureScheme]) -> Option<Arc<CertifiedKey>> {
        self.0.key.choose_scheme(schemes).map(|_| self.0.clone())
    }

    fn has_certs(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// A key file and a self-signed certificate of it, valid from `from` for 30 days.
    fn write(state: &std::path::Path, from: SystemTime, names: [&str; 2]) {
        let key = rcgen::KeyPair::generate().unwrap();
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        params.not_before = from.into();
        params.not_after = (from + Duration::from_secs(30 * 86_400)).into();
        let certificate = params.self_signed(&key).unwrap();
        std::fs::write(state.join(names[0]), certificate.pem()).unwrap();
        std::fs::write(state.join(names[1]), key.serialize_der()).unwrap();
    }

    /// The certificate is renewed two thirds of the way through; at once when it is not its
    /// key's, as after a renewal cut between the two files, and then it is not used.
    #[test]
    fn a_certificate_and_its_key() {
        let state = std::env::temp_dir().join(format!("qdw-identity-{}", std::process::id()));
        std::fs::create_dir_all(&state).unwrap();
        let identity = Identity {
            state: state.clone(),
            tpm: None,
            refused: Mutex::default(),
            no_longer_serves: Notify::new(),
        };
        assert!(identity.validity().is_none());
        assert!(identity.certified_key().is_err());

        // Whole seconds, as certificates have.
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
        let from = SystemTime::UNIX_EPOCH + Duration::from_secs(now.unwrap().as_secs());
        let days = |n: u64| Duration::from_secs(n * 86_400);
        write(&state, from, ["host.pem", "host-key.pk8"]);
        assert_eq!(identity.validity().unwrap().renew_at(), from + days(20));
        assert_eq!(identity.certified_key().unwrap().1, from + days(30));

        write(&state, from, ["host.pem", "other-key.pk8"]);
        assert!(identity.validity().is_none());
        assert!(identity.certified_key().is_err());
        std::fs::remove_dir_all(&state).unwrap();
    }

    /// Against a TPM (`QDW_TEST_TPM`, see `tpm::tests`): the certificate no longer serves once the
    /// TPM did not load its key, as after it was cleared, until there is another key.
    #[test]
    fn a_key_the_tpm_does_not_load() {
        let Ok(tcti) = std::env::var("QDW_TEST_TPM") else {
            eprintln!("skipped: QDW_TEST_TPM, a TPM's TCTI, is not set");
            return;
        };
        let state = std::env::temp_dir().join(format!("qdw-refused-{}", std::process::id()));
        std::fs::create_dir_all(&state).unwrap();
        // The TPM's context is closed before the identity's: a simulator takes one at a time.
        let (key, foreign) = {
            let mut tpm = Tpm::open(&tcti).unwrap();
            let srk = tpm.srk().unwrap();
            let key = tpm.create_host_key(srk).unwrap();
            let other = tpm.create_host_key(srk).unwrap();
            tpm.flush(srk);
            let foreign = Blobs {
                public: key.public.clone(),
                private: other.private,
            };
            (key, foreign)
        };
        let issuer = rcgen::Issuer::new(
            rcgen::CertificateParams::default(),
            rcgen::KeyPair::generate().unwrap(),
        );
        let point = crate::host::attestation::tests::Point(Tpm::point(&key.public).unwrap());
        let certificate = rcgen::CertificateParams::default()
            .signed_by(&point, &issuer)
            .unwrap();
        std::fs::write(state.join("host.pem"), certificate.pem()).unwrap();
        let blobs = state.join("host-key.blobs");
        std::fs::write(&blobs, foreign.to_bytes().unwrap()).unwrap();

        let identity = Identity {
            state: state.clone(),
            tpm: Some(TpmWorker::start(&tcti).unwrap()),
            refused: Mutex::default(),
            no_longer_serves: Notify::new(),
        };
        assert!(identity.validity().is_some());
        assert!(identity.certified_key().is_err());
        assert!(identity.validity().is_none());

        std::fs::write(&blobs, key.to_bytes().unwrap()).unwrap();
        assert!(identity.validity().is_some());
        assert!(identity.certified_key().is_ok());
        std::fs::remove_dir_all(&state).unwrap();
    }
}

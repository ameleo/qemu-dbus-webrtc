# Security standards

How qemu-dbus-webrtc stands against public security recommendations from ANSSI (the French
national cybersecurity agency) and NIST. Each row names a recommendation by its number in the
document listed below, says how the project meets it, and marks it:

- **Met**: the project does what the recommendation asks.
- **Partial**: part of it, the rest is listed.
- **Gap**: not done yet.
- **Deployment**: up to whoever installs the server.

The table follows the code: a change that affects a row updates it in the same pull request.

## Documents

| Short name | Document |
|---|---|
| ANSSI TLS | *Recommandations de sécurité relatives à TLS*, v1.2, 26 March 2020 |
| ANSSI Crypto | *Règles et recommandations concernant le choix et le dimensionnement des mécanismes cryptographiques*, ANSSI-PG-083, v3.00, 20 March 2026 |
| ANSSI Auth | *Recommandations relatives à l'authentification multifacteur et aux mots de passe*, v2.0, 8 October 2021 |
| ANSSI Linux | *Recommandations de sécurité relatives à un système GNU/Linux*, v2.0, 3 October 2022 |
| ANSSI Admin | *Recommandations relatives à l'administration sécurisée des systèmes d'information*, ANSSI-PA-022, v3.0, 11 May 2021 |
| ANSSI PQC | *Avis de l'ANSSI sur la migration vers la cryptographie post-quantique (suivi 2023)*, 21 December 2023 |
| ANSSI TLS PQ | *Transition post-quantique de TLS 1.3*, ANSSI-FT-115, 2 February 2026 |
| NIST 800-63B | NIST SP 800-63B, *Digital Identity Guidelines: Authentication and Authenticator Management*, revision 4 (August 2025) |

## TLS (the viewer's page and signaling, the connection to a broker)

rustls on aws-lc-rs, with its default protocol versions and cipher suites; the server chooses the
suite and resumes no session ([server/src/tls.rs](../server/src/tls.rs)).

| Recommendation | Status | How |
|---|---|---|
| ANSSI TLS R2: up-to-date components | Met | rustls and aws-lc-rs follow their releases (Cargo.lock, Dependabot) |
| ANSSI TLS R3, R4: prefer TLS 1.3, accept TLS 1.2, nothing older | Met | rustls implements TLS 1.3 and 1.2 only |
| ANSSI TLS R6, R7: forward secrecy, ECDHE | Met | Every key exchange is ephemeral: X25519MLKEM768, then ECDHE (P-384, X25519, P-256) |
| ANSSI TLS R9, R10, R11: AES or ChaCha20, AEAD, SHA-2 | Met | rustls's suites are AES-GCM and ChaCha20-Poly1305 with SHA-256/384, no CBC |
| ANSSI TLS R12: several cipher suites | Met | AES-256-GCM, AES-128-GCM and ChaCha20-Poly1305, in TLS 1.3 and 1.2 |
| ANSSI TLS R13: the server's order of suites prevails | Met | AES-256-GCM first, whatever the client's order |
| ANSSI TLS R14: the recommended extensions | Met | rustls supports them, `extended_master_secret` included. Not `encrypt_then_mac`, which concerns CBC suites only |
| ANSSI TLS R16: none of the discouraged extensions | Met | The server answers none of them (`max_fragment_length`, `truncated_hmac`, `heartbeat`, `early_data`...) |
| ANSSI TLS R17, R18: robust randoms, the server's with the downgrade marker | Met | aws-lc-rs's generator; rustls marks the random of a TLS 1.2 answer |
| ANSSI TLS R19: no TLS compression | Met | rustls does not implement it |
| ANSSI TLS R23: no 0-RTT data | Met | The server accepts no early data (rustls default) |
| ANSSI TLS R20, R21: tickets of 24 h at most, resumption with a key exchange | Met | The server issues no ticket and keeps no session: every connection makes a new key exchange |
| ANSSI TLS R22: secure renegotiation | Met | rustls does not renegotiate, and answers `renegotiation_info` in TLS 1.2 |
| ANSSI TLS R24 to R39: the certificate (signature, validity, key size, usages, revocation, CT) | Deployment | The certificate is the administrator's; one from a public CA meets most of them |
| ANSSI PQC §1.1, ANSSI TLS PQ §3.2.1: hybrid key exchange during the transition | Met | X25519MLKEM768 comes first; P-384, X25519 and P-256 for clients without it |
| ANSSI PQC (ML-KEM parameters): security level 3 or, preferably, 5 | Met | ML-KEM-768 is level 3 |
| ANSSI Crypto RègleTailleCléSym, RecoPQTailleCléSym: symmetric keys of 128 bits at least, 192 against a quantum computer | Met | AES-256 with every client that supports it, 128 bits at least otherwise |
| ANSSI Crypto RègleMAC: integrity tags of 96 bits at least (media) | Partial | SRTP with AES-GCM comes first (128-bit tags); a client without it gets `AES128_CM_SHA1_80`, whose tag is 80 bits |
| Media (WebRTC DTLS-SRTP) key exchange | Gap | Not post-quantum: DTLS 1.2 as WebRTC uses it, ECDHE only |

## Authentication (direct mode)

Accounts in the configuration ([docs/configuration.md](configuration.md#accounts)). In broker mode
the server takes no password: the broker authenticates users (with its identity provider's
multifactor authentication), and the host takes sessions only through its mutually
authenticated connection to the broker.

| Recommendation | Status | How |
|---|---|---|
| ANSSI Auth R1, R2; NIST 800-63B §2.2 (AAL2): multifactor authentication | Partial | Broker mode: the identity provider's. Direct mode: password only (AAL1) |
| ANSSI Auth R11; NIST 800-63B §2.1, §3.1.1.2: authenticate over a protected channel | Met | HTTPS only; the password goes through the TLS connection of the signaling |
| ANSSI Auth R29; NIST 800-63B §3.1.1.2: memory-hard password hashing | Met | Argon2id with m = 64 MiB, t = 3, p = 4: RFC 9106's second recommended option |
| ANSSI Auth R28: a random salt of at least 128 bits; NIST 800-63B §3.1.1.2: at least 32 bits | Met | 128-bit random salt per hash |
| ANSSI Auth R14: no information on why authentication failed | Met | One answer for a wrong password, an unknown user, and a VM the account may not open or that does not exist; one hash check whatever the user |
| ANSSI Auth R10; NIST 800-63B §3.2.2: limit failed attempts (NIST: disable after at most 100 consecutive failures) | Met | Per user name, known or not: after 5 consecutive failures, a wait from 30 s doubling up to an hour; at 100, disabled until the server restarts; one second of delay on every refusal |
| ANSSI Auth R9: keep a history of authentication use | Met | Sign-ins and refusals in the Linux audit trail |
| ANSSI Auth R21; NIST 800-63B §3.1.1.2: minimum length (ANSSI: 9 to 15 and more by sensitivity; NIST: 15 single-factor) | Met | `hash-password` takes 15 characters or more, counted as Unicode code points |
| ANSSI Auth R27; NIST 800-63B §3.1.1.2: check against a blocklist of common and compromised passwords | Met | `hash-password` refuses what zxcvbn finds in its lists of leaked passwords and common words, or in predictable patterns, and says why. Passwords hashed before this were not checked |
| ANSSI Auth R22; NIST 800-63B §3.1.1.2: no maximum length (NIST: at least 64 accepted) | Met | No maximum |
| ANSSI Auth R24; NIST 800-63B §3.1.1.2: no periodic expiry, no composition rules | Met | None imposed |
| ANSSI Auth R12; NIST 800-63B §2.1.3, §5.2: limit an authenticated session's lifetime (NIST AAL1: overall timeout, at most 30 days) | Met | `[auth] session_hours`, 12 by default, 1 to 720: the server ends the session and the page asks for the password again. Counted from each sign-in. No idle timeout (optional at AAL1) |

## The host (packaged service on Enterprise Linux)

[docs/deployment.md](deployment.md), [packaging/qemu-dbus-webrtc.service](../packaging/qemu-dbus-webrtc.service),
[packaging/selinux](../packaging/selinux).

| Recommendation | Status | How |
|---|---|---|
| ANSSI Linux R35: a unique, dedicated service account | Met | `qemu-dbus-webrtc`, not root, not in `libvirt`; libvirt's adapter has its own, `qdw-adapter-libvirt`, and the GPU metrics service a dynamic one |
| ANSSI Linux R37, R46: mandatory access control, SELinux enforcing with the targeted policy | Met | Tested enforcing; the `-selinux` package adds the module |
| ANSSI Linux R64: run services with the least privileges | Met | One capability (`CAP_AUDIT_WRITE`), `NoNewPrivileges`; reading the GPUs' counters takes another (`CAP_PERFMON`), held by an optional service of its own, without network |
| ANSSI Linux R65: isolate services with the kernel's confinement and filtering | Met | Own SELinux domain (`qemu_dbus_webrtc_t`); systemd sandbox: read-only system, private `/tmp`, system call filter, restricted address families, namespaces, devices (the GPUs and the TPM only) |
| ANSSI Linux R78: network services in separate environments | Met | Own account and SELinux domain |
| ANSSI Linux R50, R51: restrict access to sensitive files | Met | Configuration 0640 and `tls/` 0750, root and the service's group; state 0700; the key can be sealed to the TPM; no core dump of the service is kept |
| ANSSI Linux R52: restrict access to sockets | Partial | Each VM's display bus admits the service by name (libvirt patch); the adapters' socket admits the group `qemu-dbus-webrtc-adapters` only; the `qemu` group still opens every VM's QMP socket and bus |
| ANSSI Linux R72, R73: dedicated service logs, auditd | Met | The service's journal; sign-ins and sessions in auditd |
| ANSSI Linux R80: reduce network services' attack surface | Met | Broker mode opens no inbound port; metrics off by default |

## Remote desktop access (administration)

| Recommendation | Status | How |
|---|---|---|
| ANSSI Admin R9--: an administration workstation reaching the office environment (for example a VDI) by remote connection only, with the functions exchanging information between the two disabled | Partial | Exchanges (clipboard, USB, printing, cameras) exist only when the VM's definition has their device (the guest agent's `fr.ameleo.agent.0` channel, `usb-redir`): a VM without them exchanges nothing, whatever a connection broker allows. A broker can allow less for a session ([ARCHITECTURE.md](../ARCHITECTURE.md#connection-broker)). No such setting in the server's own configuration yet |

## Other measures

Measures that are not tied to a numbered recommendation above.

| Measure | Status | How |
|---|---|---|
| The page runs its own code only, and no other site can frame it | Met | Content Security Policy without inline script or style, `X-Frame-Options: DENY`, `nosniff`, `no-referrer` ([server/src/session/http.rs](../server/src/session/http.rs)) |
| Another site's page cannot open a session from the user's browser | Met | The signaling refuses a WebSocket whose `Origin` is not the server's |
| The browser keeps to HTTPS (HSTS) | Met | `Strict-Transport-Security` for a year on every answer of the server, without its subdomains ([deployment.md](deployment.md#certificate)) |
| Input from the network and the guests is fuzzed | Met | On pull requests and every night ([fuzz.yml](../.github/workflows/fuzz.yml)) |
| Known vulnerabilities in the dependencies are followed | Met | RustSec's advisories checked every day and when Cargo.lock changes ([audit.yml](../.github/workflows/audit.yml)); Dependabot's alerts and updates |
| Vulnerabilities can be reported privately | Met | [SECURITY.md](../SECURITY.md) |
| The origin of a release can be checked | Met | From 0.12.2: signed RPMs, and a provenance attestation that names the workflow and the commit ([deployment.md](deployment.md)) |
| A release lists its components (SBOM) | Met | From 0.12.2: a CycloneDX file for each program, with its Rust dependencies; the system libraries are the RPM's dependencies |

// SPDX-License-Identifier: MPL-2.0

//! The VMs of libvirt for qemu-dbus-webrtc, through libvirt-dbus (`org.libvirt` on the system
//! bus): every domain with a D-Bus display (`<graphics type='dbus'>`), by UUID and name, its
//! state, the bus of its display while it runs (from its live definition); started, reset and
//! powered off through libvirt. libvirt's domain events are followed as they come.
//!
//! The reference adapter of `docs/design/vm-adapters.md`.
//!
//! Usage: `qdw-adapter-libvirt [--no-start]`. `--no-start`: the server is not offered to start
//! a domain that is off. The server's socket: `QDW_ADAPTER_SOCKET`, or the default.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use qdw_adapter::{Action, Adapter, Display, Error, Events, State, Vm};
use tracing::{debug, info, warn};
use zbus::OwnedObjectPath;

/// libvirt's domain states (`virDomainState`, libvirt-domain.h).
const VIR_DOMAIN_RUNNING: i32 = 1;
const VIR_DOMAIN_BLOCKED: i32 = 2;
const VIR_DOMAIN_PAUSED: i32 = 3;
const VIR_DOMAIN_SHUTDOWN: i32 = 4;
const VIR_DOMAIN_PMSUSPENDED: i32 = 7;

/// How long to wait before following libvirt's events again, when they stopped.
const RETRY: Duration = Duration::from_secs(5);
/// How often the domains are listed even without events: one missed is caught up.
const SWEEP: Duration = Duration::from_secs(60);

#[zbus::proxy(
    interface = "org.libvirt.Connect",
    default_service = "org.libvirt",
    default_path = "/org/libvirt/QEMU"
)]
trait Connect {
    fn list_domains(&self, flags: u32) -> zbus::Result<Vec<OwnedObjectPath>>;
    #[zbus(name = "DomainLookupByUUID")]
    fn domain_lookup_by_uuid(&self, uuid: &str) -> zbus::Result<OwnedObjectPath>;
    #[zbus(signal)]
    fn domain_event(&self, domain: OwnedObjectPath, event: i32, detail: i32) -> zbus::Result<()>;
}

#[zbus::proxy(interface = "org.libvirt.Domain", default_service = "org.libvirt")]
trait Domain {
    fn create(&self, flags: u32) -> zbus::Result<()>;
    fn reset(&self, flags: u32) -> zbus::Result<()>;
    fn destroy(&self, flags: u32) -> zbus::Result<()>;
    #[zbus(name = "GetXMLDesc")]
    fn get_xml_desc(&self, flags: u32) -> zbus::Result<String>;
    fn get_state(&self, flags: u32) -> zbus::Result<(i32, i32)>;
    #[zbus(property)]
    fn name(&self) -> zbus::Result<String>;
    #[zbus(property, name = "UUID")]
    fn uuid(&self) -> zbus::Result<String>;
}

struct Libvirt {
    system: zbus::Connection,
    /// Offer to start the domains that are off.
    start: bool,
    /// The last VM read of each domain, by its object path: what a failed read keeps.
    read: std::sync::Mutex<HashMap<String, Vm>>,
}

impl Libvirt {
    /// The domain at `path`. Its properties are read when asked, not cached: zbus's cache fails
    /// on some of libvirt's domain properties ("incorrect type").
    async fn domain(&self, path: OwnedObjectPath) -> zbus::Result<DomainProxy<'static>> {
        DomainProxy::builder(&self.system)
            .path(path)
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
    }

    async fn by_uuid(&self, uuid: &str) -> Result<DomainProxy<'static>, Error> {
        let path = ConnectProxy::new(&self.system)
            .await?
            .domain_lookup_by_uuid(uuid)
            .await
            .map_err(|e| Error::NotFound(format!("{uuid}: {e}")))?;
        Ok(self.domain(path).await?)
    }

    /// The VM of the domain at `path`: `None` for one without a D-Bus display.
    async fn vm(&self, path: OwnedObjectPath) -> Result<Option<Vm>> {
        let domain = self.domain(path).await?;
        // The live definition of a running domain: its display's bus is in it.
        let xml = domain.get_xml_desc(0).await.context("its definition")?;
        let Some(graphics) = dbus_graphics(&xml) else {
            return Ok(None);
        };
        let (state, _reason) = domain.get_state(0).await.context("its state")?;
        let state = match state {
            VIR_DOMAIN_RUNNING | VIR_DOMAIN_BLOCKED => State::Running,
            VIR_DOMAIN_PAUSED | VIR_DOMAIN_PMSUSPENDED => State::Paused,
            VIR_DOMAIN_SHUTDOWN => State::Stopping,
            _ => State::Off,
        };
        let runs = matches!(state, State::Running | State::Paused | State::Stopping);
        let mut actions = Vec::new();
        if state == State::Off && self.start {
            actions.push(Action::Start);
        }
        if runs {
            actions.extend([Action::Reset, Action::PowerOff]);
        }
        Ok(Some(Vm {
            uuid: domain.uuid().await.context("its UUID")?,
            names: vec![domain.name().await.context("its name")?],
            // The title, when the VM manager keeps its own name there: OpenNebula names the
            // domain `one-<ID>` and puts the VM's name in `<title>`.
            label: title(&xml),
            state,
            actions,
            // A peer-to-peer display (p2p='yes') has no bus to join.
            display: runs
                .then(|| attribute(graphics, "address"))
                .flatten()
                .map(Display::Bus),
        }))
    }

    async fn vms(&self) -> Result<Vec<Vm>> {
        let paths = ConnectProxy::new(&self.system)
            .await?
            .list_domains(0)
            .await
            .context("listing the domains")?;
        let mut reads = Vec::new();
        for path in paths {
            let read = self.vm(path.clone()).await;
            if let Err(e) = &read {
                debug!(path = %path, error = %format!("{e:#}"), "domain not read");
            }
            reads.push((path.to_string(), read.ok()));
        }
        Ok(merge(&mut self.read.lock().unwrap(), reads))
    }

    /// Follow libvirt's domain events until they stop, telling the server of each change.
    async fn follow(&self, events: &Events, known: &mut HashMap<String, Vm>) -> Result<()> {
        let mut changes = ConnectProxy::new(&self.system)
            .await?
            .receive_domain_event()
            .await?;
        // Followed before listed: no change is missed in between.
        self.tell(events, known).await?;
        let mut sweep = tokio::time::interval(SWEEP);
        loop {
            tokio::select! {
                change = changes.next() => {
                    if change.is_none() {
                        bail!("libvirt-dbus's events stopped");
                    }
                }
                _ = sweep.tick() => {}
            }
            self.tell(events, known).await?;
        }
    }

    /// List the domains, and tell the server of the differences with `known`.
    async fn tell(&self, events: &Events, known: &mut HashMap<String, Vm>) -> Result<()> {
        let now: HashMap<String, Vm> = self
            .vms()
            .await?
            .into_iter()
            .map(|vm| (vm.uuid.clone(), vm))
            .collect();
        for (uuid, vm) in &now {
            if known.get(uuid) != Some(vm) {
                debug!(uuid, state = vm.state.as_str(), "domain changed");
                events.changed(vm).await;
            }
        }
        for uuid in known.keys() {
            if !now.contains_key(uuid) {
                debug!(uuid, "domain gone");
                events.removed(uuid).await;
            }
        }
        *known = now;
        Ok(())
    }
}

impl Adapter for Libvirt {
    fn name(&self) -> &str {
        "libvirt"
    }

    async fn list(&self) -> Result<Vec<Vm>, Error> {
        self.vms()
            .await
            .map_err(|e| Error::Failed(format!("{e:#}")))
    }

    async fn start(&self, uuid: &str) -> Result<(), Error> {
        if !self.start {
            return Err(Error::Unsupported("started from libvirt only".into()));
        }
        let domain = self.by_uuid(uuid).await?;
        info!(uuid, "starting the domain");
        domain
            .create(0)
            .await
            .map_err(|e| Error::Failed(format!("starting the domain: {e}")))
    }

    async fn reset(&self, uuid: &str) -> Result<(), Error> {
        let domain = self.by_uuid(uuid).await?;
        info!(uuid, "resetting the domain");
        domain
            .reset(0)
            .await
            .map_err(|e| Error::Failed(format!("resetting the domain: {e}")))
    }

    async fn power_off(&self, uuid: &str) -> Result<(), Error> {
        let domain = self.by_uuid(uuid).await?;
        info!(uuid, "powering the domain off");
        domain
            .destroy(0)
            .await
            .map_err(|e| Error::Failed(format!("powering the domain off: {e}")))
    }

    async fn watch(&self, events: Events) {
        let mut known = HashMap::new();
        loop {
            if let Err(e) = self.follow(&events, &mut known).await {
                warn!(error = %format!("{e:#}"), "libvirt's events");
            }
            tokio::time::sleep(RETRY).await;
        }
    }
}

/// The VMs, from the domains listed and what was read of each (`None`: the read failed),
/// with `known`, the last VM read of each domain by path. A domain listed but not read keeps
/// its last VM: it is not gone, only a domain no longer listed is.
fn merge(known: &mut HashMap<String, Vm>, reads: Vec<(String, Option<Option<Vm>>)>) -> Vec<Vm> {
    let listed: std::collections::HashSet<String> = reads.iter().map(|(p, _)| p.clone()).collect();
    known.retain(|path, _| listed.contains(path));
    for (path, read) in reads {
        match read {
            Some(Some(vm)) => {
                known.insert(path, vm);
            }
            // Read: no D-Bus display.
            Some(None) => {
                known.remove(&path);
            }
            None => {}
        }
    }
    known.values().cloned().collect()
}

/// The D-Bus `<graphics>` element of a domain definition, up to its first `>`.
fn dbus_graphics(xml: &str) -> Option<&str> {
    let mut rest = xml;
    while let Some(start) = rest.find("<graphics") {
        let element = &rest[start..];
        let end = element.find('>')?;
        let tag = &element[..end];
        if attribute(tag, "type").as_deref() == Some("dbus") {
            return Some(tag);
        }
        rest = &element[end..];
    }
    None
}

/// The `<title>` of a domain definition, its entities decoded and its spaces trimmed; `None`
/// when it has none or an empty one. libvirt writes it before `<metadata>`, whose content is
/// another application's XML: only what comes before is searched.
fn title(xml: &str) -> Option<String> {
    let head = xml.find("<metadata").map_or(xml, |end| &xml[..end]);
    let start = head.find("<title>")? + "<title>".len();
    let end = head[start..].find("</title>")?;
    let title = unescape(head[start..start + end].trim());
    (!title.is_empty()).then_some(title)
}

/// The value of an XML attribute in a start tag, quoted either way, its entities decoded.
fn attribute(tag: &str, name: &str) -> Option<String> {
    for quote in ['\'', '"'] {
        let key = format!(" {name}={quote}");
        if let Some(start) = tag.find(&key) {
            let value = &tag[start + key.len()..];
            return value.find(quote).map(|end| unescape(&value[..end]));
        }
    }
    None
}

/// XML's predefined entities decoded (`&amp;` last, so that `&amp;lt;` stays `&lt;`).
fn unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let mut start = true;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--no-start" => start = false,
            _ => bail!("usage: qdw-adapter-libvirt [--no-start]"),
        }
    }
    let system = zbus::Connection::system().await.context("the system bus")?;
    let libvirt = Libvirt {
        system,
        start,
        read: Default::default(),
    };
    tokio::select! {
        _ = qdw_adapter::run(libvirt) => unreachable!(),
        result = tokio::signal::ctrl_c() => result?,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A domain that fails to answer is kept as last read; one no longer listed is gone.
    #[test]
    fn a_failed_read_is_not_a_removal() {
        let vm = |uuid: &str, state| Vm {
            uuid: uuid.into(),
            names: vec![uuid.into()],
            label: None,
            state,
            actions: Vec::new(),
            display: None,
        };
        let uuids = |mut vms: Vec<Vm>| {
            vms.sort_by(|a, b| a.uuid.cmp(&b.uuid));
            vms.into_iter()
                .map(|vm| (vm.uuid, vm.state))
                .collect::<Vec<_>>()
        };
        let mut known = HashMap::new();
        let first = merge(
            &mut known,
            vec![
                ("/a".into(), Some(Some(vm("a", State::Running)))),
                ("/b".into(), Some(Some(vm("b", State::Off)))),
                ("/c".into(), None),
            ],
        );
        assert_eq!(
            uuids(first),
            [("a".into(), State::Running), ("b".into(), State::Off)]
        );
        // a fails to answer: kept as it was; b changed; c read at last.
        let second = merge(
            &mut known,
            vec![
                ("/a".into(), None),
                ("/b".into(), Some(Some(vm("b", State::Running)))),
                ("/c".into(), Some(Some(vm("c", State::Off)))),
            ],
        );
        assert_eq!(
            uuids(second),
            [
                ("a".into(), State::Running),
                ("b".into(), State::Running),
                ("c".into(), State::Off)
            ]
        );
        // a no longer listed: gone; c lost its D-Bus display: gone.
        let third = merge(
            &mut known,
            vec![
                ("/b".into(), Some(Some(vm("b", State::Running)))),
                ("/c".into(), Some(None)),
            ],
        );
        assert_eq!(uuids(third), [("b".into(), State::Running)]);
    }

    #[test]
    fn the_title_of_a_definition() {
        let opennebula = "<domain type='kvm'>\n  <name>one-42</name>\n  \
                          <title>Desk &amp; Alice</title>\n  <uuid>c6a5b3c4-2f6e-4a8e-9d1b-0d3c1f0e7a42</uuid>\n\
                          </domain>";
        assert_eq!(title(opennebula).as_deref(), Some("Desk & Alice"));
        assert_eq!(title("<domain><name>a</name></domain>"), None);
        assert_eq!(title("<domain><title>  </title></domain>"), None);
        // Another application's metadata is not the domain's title.
        let metadata = "<domain><name>a</name><metadata><app xmlns='urn:x'>\
                        <title>not it</title></app></metadata></domain>";
        assert_eq!(title(metadata), None);
    }

    #[test]
    fn the_display_of_a_definition() {
        let live = "<domain type='kvm'>\n  <graphics type='spice' port='5900'/>\n  \
                    <graphics type='dbus' address='unix:path=/run/libvirt/qemu/dbus/6-win-dbus.sock'>\n  \
                    <gl enable='yes'/>\n  </graphics>\n</domain>";
        let graphics = dbus_graphics(live).unwrap();
        assert_eq!(
            attribute(graphics, "address").as_deref(),
            Some("unix:path=/run/libvirt/qemu/dbus/6-win-dbus.sock")
        );
        let escaped =
            "<graphics type='dbus' address='unix:path=/run/a&amp;b&apos;c&amp;lt;d.sock'>";
        assert_eq!(
            attribute(dbus_graphics(escaped).unwrap(), "address").as_deref(),
            Some("unix:path=/run/a&b'c&lt;d.sock")
        );
        let inactive = "<domain>\n  <graphics type=\"dbus\">\n  </graphics>\n</domain>";
        assert_eq!(attribute(dbus_graphics(inactive).unwrap(), "address"), None);
        assert_eq!(
            dbus_graphics("<domain><graphics type='vnc'/></domain>"),
            None
        );
    }
}

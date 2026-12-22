// SPDX-License-Identifier: MPL-2.0

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::sync::mpsc;

use super::*;
use crate::wire::{AdapterProxy, HOST_PATH};

/// A server: takes one adapter, tells who registered.
struct Host {
    registered: mpsc::UnboundedSender<String>,
}

#[zbus::interface(name = "fr.ameleo.Host.Adapters1")]
impl Host {
    fn register(&self, name: String, _options: HashMap<String, zbus::OwnedVariant>) {
        self.registered.send(name).unwrap();
    }

    #[zbus(property)]
    fn version(&self) -> u32 {
        wire::VERSION
    }
}

fn socket(test: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("qdw-adapter-{test}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("adapters.socket")
}

/// Accept the adapter at `socket`; the connection and the name it registered under.
async fn accept(listener: &tokio::net::UnixListener) -> (zbus::Connection, String) {
    let (stream, _) = listener.accept().await.unwrap();
    let (registered, mut names) = mpsc::unbounded_channel();
    let connection = zbus::connection::Builder::unix_stream(stream.into_std().unwrap())
        .server(zbus::Guid::generate())
        .p2p()
        .serve_at(HOST_PATH, Host { registered })
        .build()
        .await
        .unwrap();
    let name = names.recv().await.unwrap();
    (connection, name)
}

fn vm(state: State) -> Vm {
    Vm {
        uuid: "c6a5b3c4-2f6e-4a8e-9d1b-0d3c1f0e7a42".into(),
        names: vec!["desk-1".into()],
        label: Some("Desk 1".into()),
        state,
        actions: vec![Action::Start],
        display: (state == State::Running).then(|| Display::Qmp("/run/test/desk-1.qmp".into())),
    }
}

/// Lists one VM, off until started; tells of the start through `watch`.
struct Fake {
    started: AtomicUsize,
    /// Set by `watch`; a start waits for it, so that its change is told.
    events: tokio::sync::watch::Sender<Option<Events>>,
}

impl Adapter for Fake {
    fn name(&self) -> &str {
        "fake"
    }

    async fn list(&self) -> Result<Vec<Vm>, Error> {
        Ok(vec![vm(if self.started.load(Ordering::SeqCst) > 0 {
            State::Running
        } else {
            State::Off
        })])
    }

    async fn start(&self, uuid: &str) -> Result<(), Error> {
        if uuid != vm(State::Off).uuid {
            return Err(Error::NotFound(uuid.into()));
        }
        self.started.fetch_add(1, Ordering::SeqCst);
        let events = self
            .events
            .subscribe()
            .wait_for(Option::is_some)
            .await
            .unwrap()
            .clone()
            .unwrap();
        events.changed(&vm(State::Running)).await;
        Ok(())
    }

    async fn watch(&self, events: Events) {
        self.events.send_replace(Some(events));
        std::future::pending::<()>().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_adapter_registers_lists_starts_and_tells() {
    let path = socket("register");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let fake = Fake {
        started: AtomicUsize::new(0),
        events: tokio::sync::watch::Sender::new(None),
    };
    let runner = tokio::spawn({
        let path = path.clone();
        async move { run_at(fake, &path).await }
    });

    let (connection, name) = accept(&listener).await;
    assert_eq!(name, "fake");
    let adapter = AdapterProxy::builder(&connection).build().await.unwrap();
    let mut changes = adapter.receive_vm_changed().await.unwrap();

    let listed: Vec<Vm> = adapter
        .list_vms()
        .await
        .unwrap()
        .into_iter()
        .map(|dict| Vm::try_from(dict).unwrap())
        .collect();
    assert_eq!(listed, vec![vm(State::Off)]);

    adapter.start(&vm(State::Off).uuid).await.unwrap();
    let changed = changes.next().await.unwrap();
    let changed = Vm::try_from(changed.args().unwrap().vm).unwrap();
    assert_eq!(changed, vm(State::Running));

    // An unknown VM: the adapter's error, by its name.
    let e = adapter.start("nope").await.unwrap_err();
    match e {
        zbus::Error::MethodError(name, _, _) => {
            assert_eq!(name.as_str(), "fr.ameleo.Adapter.Error.NotFound")
        }
        e => panic!("{e}"),
    }
    // Not implemented: unsupported.
    let e = adapter.reset(&vm(State::Off).uuid).await.unwrap_err();
    match e {
        zbus::Error::MethodError(name, _, _) => {
            assert_eq!(name.as_str(), "fr.ameleo.Adapter.Error.Unsupported")
        }
        e => panic!("{e}"),
    }

    // The server goes, then comes back: the adapter registers again.
    drop(adapter);
    drop(changes);
    drop(connection);
    let (_connection, name) = accept(&listener).await;
    assert_eq!(name, "fake");

    runner.abort();
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

/// The dictionary's keys, as the contract names them.
#[tokio::test(flavor = "multi_thread")]
async fn the_dictionary_keys_are_the_contracts() {
    let path = socket("keys");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    struct Running;
    impl Adapter for Running {
        fn name(&self) -> &str {
            "running"
        }
        async fn list(&self) -> Result<Vec<Vm>, Error> {
            Ok(vec![vm(State::Running)])
        }
        async fn start(&self, _: &str) -> Result<(), Error> {
            Ok(())
        }
    }
    let runner = tokio::spawn({
        let path = path.clone();
        async move { run_at(Running, &path).await }
    });
    let (connection, _) = accept(&listener).await;
    let reply = connection
        .call_method(
            None::<&str>,
            ADAPTER_PATH,
            Some(ADAPTER_INTERFACE),
            "ListVms",
            &(),
        )
        .await
        .unwrap();
    let vms: Vec<HashMap<String, zbus::OwnedVariant>> = reply.body().deserialize().unwrap();
    let mut keys: Vec<&str> = vms[0].keys().map(String::as_str).collect();
    keys.sort();
    assert_eq!(
        keys,
        ["actions", "display", "label", "names", "state", "uuid"]
    );
    runner.abort();
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn unknown_values_and_keys_are_ignored_and_bad_ones_refused() {
    let dict = VmDict {
        uuid: Some("u".into()),
        names: None,
        label: Some("  ".into()),
        state: Some("hibernating".into()),
        actions: Some(vec!["start".into(), "migrate".into()]),
        display: Some(wire::DisplayDict {
            kind: Some("vnc".into()),
            path: None,
            address: None,
        }),
    };
    let vm = Vm::try_from(dict).unwrap();
    assert_eq!(vm.state, State::Off);
    assert_eq!(vm.actions, vec![Action::Start]);
    assert_eq!(vm.display, None);
    // A blank label is none.
    assert_eq!(vm.label, None);

    let relative = VmDict {
        uuid: Some("u".into()),
        state: Some("running".into()),
        display: Some(wire::DisplayDict {
            kind: Some("qmp".into()),
            path: Some("desk.qmp".into()),
            address: None,
        }),
        ..VmDict::default()
    };
    assert!(Vm::try_from(relative).is_err());
    assert!(
        Vm::try_from(VmDict {
            state: Some("off".into()),
            ..VmDict::default()
        })
        .is_err()
    );
}

/// The polls tell the differences from what the server listed, and nothing while it lists.
#[test]
fn the_polls_compare_with_the_servers_list() {
    let told = |signals: Vec<Signal>| -> Vec<String> {
        signals
            .into_iter()
            .map(|signal| match signal {
                Signal::Changed(dict) => format!("changed {}", dict.state.unwrap()),
                Signal::Removed(uuid) => format!("removed {uuid}"),
            })
            .collect()
    };
    let mut baseline = Baseline::default();
    // Not listed yet: nothing to tell.
    assert!(told(baseline.polled(0, vec![vm(State::Off)])).is_empty());

    // The server listed the VM off; it runs before the first poll: told.
    baseline.listed(&[vm(State::Off)]);
    let since = baseline.generation;
    assert_eq!(
        told(baseline.polled(since, vec![vm(State::Running)])),
        ["changed running"]
    );
    assert!(told(baseline.polled(since, vec![vm(State::Running)])).is_empty());

    // The server listed while a poll ran: the poll is not compared.
    let since = baseline.generation;
    baseline.listed(&[vm(State::Off)]);
    assert!(told(baseline.polled(since, vec![vm(State::Running)])).is_empty());

    // Gone: told; back: told.
    let since = baseline.generation;
    assert_eq!(
        told(baseline.polled(since, Vec::new())),
        [format!("removed {}", vm(State::Off).uuid)]
    );
    assert_eq!(
        told(baseline.polled(since, vec![vm(State::Off)])),
        ["changed off"]
    );
}

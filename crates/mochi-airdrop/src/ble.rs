//! A connection-scoped BlueZ broadcast to wake nearby AirDrop peers. This
//! does not scan, pair, or change the Bluetooth adapter or Wi-Fi interface.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex as StdMutex, OnceLock, Weak},
    time::Duration,
};

use futures_util::StreamExt;
use tokio::{
    sync::{watch, Mutex},
    time::{sleep, timeout},
};
use zbus::{
    fdo::{DBusProxy, ManagedObjects, ObjectManagerProxy},
    names::{BusName, OwnedUniqueName},
    proxy::CacheProperties,
    zvariant::{ObjectPath, OwnedObjectPath, Value},
    Address, Connection, Proxy,
};

const BLUEZ: &str = "org.bluez";
const MANAGER: &str = "org.bluez.LEAdvertisingManager1";
const ADAPTER: &str = "org.bluez.Adapter1";
const PATH: &str = "/org/mochi/AirDrop/Wake";
const COMPANY: u16 = 0x004c;
const PAYLOAD: [u8; 20] = [
    0x05, 0x12, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];
const CALL_LIMIT: Duration = Duration::from_secs(2);
pub(crate) const START_LIMIT: Duration = Duration::from_secs(6);
const RETRY: Duration = Duration::from_secs(3);
const CHECK: Duration = Duration::from_secs(3);
pub(crate) const UNAVAILABLE: &str =
    "Bluetooth could not advertise AirDrop discovery. Check that Bluetooth is enabled and BlueZ is running.";

struct Advertisement {
    owner: Arc<StdMutex<Option<OwnedUniqueName>>>,
    release: watch::Sender<()>,
}

#[zbus::interface(name = "org.bluez.LEAdvertisement1")]
impl Advertisement {
    // Release is a method, not a signal. Only the BlueZ instance which
    // registered this object gets to change the current wake state.
    fn release(&self, #[zbus(header)] header: zbus::message::Header<'_>) {
        let owner = self.owner.lock().unwrap();
        if owner
            .as_ref()
            .is_some_and(|name| header.sender() == Some(name.inner()))
        {
            self.release.send_replace(());
        }
    }

    #[zbus(property, name = "Type")]
    fn kind(&self) -> &'static str {
        "broadcast"
    }

    #[zbus(property)]
    fn manufacturer_data(&self) -> HashMap<u16, Value<'static>> {
        HashMap::from([(COMPANY, Value::from(PAYLOAD.to_vec()))])
    }
}

#[derive(Default)]
struct Registry {
    lease: Weak<Lease>,
    finished: Option<watch::Receiver<()>>,
}

struct Lease {
    ready: watch::Receiver<bool>,
    finished: watch::Receiver<()>,
    // Last owner dropping closes this channel and asks the worker to stop.
    _stop: watch::Sender<()>,
}

pub(crate) struct Wake(Arc<Lease>);

impl Wake {
    pub(crate) fn active(&self) -> bool {
        *self.0.ready.borrow()
    }

    pub(crate) async fn stop(self) {
        let mut finished = self.0.finished.clone();
        // Only wait when nobody else needs the advertisement.
        if Arc::into_inner(self.0).is_some() {
            let _ = finished.changed().await;
        }
    }
}

fn registry() -> &'static Mutex<Registry> {
    static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
    REGISTRY.get_or_init(Mutex::default)
}

pub(crate) async fn wake() -> Result<Wake, String> {
    acquire(registry(), None).await
}

/// A running receiver keeps its lease even while Bluetooth is off.
/// This starts the advertisement worker, but doesn't wait for the radio.
pub(crate) async fn retain() -> Result<Wake, String> {
    timeout(START_LIMIT, acquire_lease(registry(), None))
        .await
        .map_err(|_| UNAVAILABLE.into())
}

async fn acquire(registry: &Mutex<Registry>, address: Option<Address>) -> Result<Wake, String> {
    timeout(START_LIMIT, async {
        let wake = acquire_lease(registry, address).await;
        let mut ready = wake.0.ready.clone();
        ready
            .wait_for(|ready| *ready)
            .await
            .map_err(|_| UNAVAILABLE.to_owned())?;
        Ok(wake)
    })
    .await
    .unwrap_or_else(|_| Err(UNAVAILABLE.into()))
}

async fn acquire_lease(registry: &Mutex<Registry>, address: Option<Address>) -> Wake {
    let mut registry = registry.lock().await;
    if let Some(lease) = registry.lease.upgrade() {
        return Wake(lease);
    }
    // Don't briefly consume two controller slots while a predecessor stops.
    if let Some(mut finished) = registry.finished.clone() {
        let _ = finished.changed().await;
    }
    let (stop, stopped) = watch::channel(());
    let (ready, state) = watch::channel(false);
    let (done, finished) = watch::channel(());
    let lease = Arc::new(Lease {
        ready: state,
        finished: finished.clone(),
        _stop: stop,
    });
    registry.lease = Arc::downgrade(&lease);
    registry.finished = Some(finished);
    tokio::spawn(async move {
        run(address, ready, stopped).await;
        drop(done);
    });
    Wake(lease)
}

fn builder(address: Option<&Address>) -> zbus::Result<zbus::connection::Builder<'_>> {
    match address {
        Some(address) => zbus::connection::Builder::address(address.clone()),
        None => zbus::connection::Builder::system(),
    }
}

async fn run(
    address: Option<Address>,
    ready: watch::Sender<bool>,
    mut stopped: watch::Receiver<()>,
) {
    let (sleeping, power) = watch::channel(false);
    let monitor = watch_sleep(address.as_ref(), sleeping);
    let advertise = advertise(address.as_ref(), ready, &mut stopped, power);
    tokio::select! {
        _ = monitor => {},
        _ = advertise => {},
    }
}

async fn watch_sleep(address: Option<&Address>, power: watch::Sender<bool>) {
    // Distribution or user policies may not provide logind. Wake remains
    // available; BlueZ restart/release handling is independent of logind.
    async fn monitor(address: Option<&Address>, power: &watch::Sender<bool>) -> zbus::Result<()> {
        let conn = builder(address)?.build().await?;
        let proxy: Proxy<'_> = zbus::proxy::Builder::new(&conn)
            .destination("org.freedesktop.login1")?
            .path("/org/freedesktop/login1")?
            .interface("org.freedesktop.login1.Manager")?
            .cache_properties(CacheProperties::No)
            .build()
            .await?;
        let mut signals = proxy.receive_signal("PrepareForSleep").await?;
        if let Ok(Ok(sleeping)) =
            timeout(CALL_LIMIT, proxy.get_property::<bool>("PreparingForSleep")).await
        {
            power.send_if_modified(|current| {
                let changed = *current != sleeping;
                *current = sleeping;
                changed
            });
        }
        while let Some(message) = signals.next().await {
            if let Ok(sleeping) = message.body().deserialize::<bool>() {
                power.send_replace(sleeping);
            }
        }
        Ok(())
    }

    loop {
        // Keep the last known suspend state if logind disappears. A
        // missing/failed monitor must not end the independent advertisement.
        let _ = monitor(address, &power).await;
        sleep(RETRY).await;
    }
}

async fn advertise(
    address: Option<&Address>,
    ready: watch::Sender<bool>,
    stopped: &mut watch::Receiver<()>,
    mut power: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            biased;
            _ = stopped.changed() => break,
            _ = power.wait_for(|sleeping| !*sleeping) => {},
        }
        let registration = tokio::select! {
            biased;
            _ = stopped.changed() => break,
            _ = power.wait_for(|sleeping| *sleeping) => continue,
            result = timeout(CALL_LIMIT, register(address)) => result,
        };
        if let Ok(Ok(Some((registered, mut released)))) = registration {
            ready.send_replace(true);
            let stopping = loop {
                tokio::select! {
                    biased;
                    _ = stopped.changed() => break true,
                    _ = power.wait_for(|sleeping| *sleeping) => break false,
                    _ = released.changed() => break false,
                    online = registered.check() => if !online { break false; },
                }
            };
            ready.send_replace(false);
            registered.unregister().await;
            if stopping {
                break;
            }
        }
        // On resume retry immediately, otherwise wait a little for BlueZ to
        // replenish controller slots/start. A failed probe must not busy loop.
        tokio::select! {
            biased;
            _ = stopped.changed() => break,
            _ = power.changed() => {},
            _ = sleep(RETRY) => {},
        }
    }
}

fn powered_adapter(objects: &ManagedObjects) -> Option<OwnedObjectPath> {
    objects
        .iter()
        .filter_map(|(path, interfaces)| {
            let index = path
                .as_str()
                .strip_prefix("/org/bluez/hci")?
                .parse::<u32>()
                .ok()?;
            let powered = interfaces.get(ADAPTER)?.get("Powered")?;
            (bool::try_from(powered).ok() == Some(true) && interfaces.contains_key(MANAGER))
                .then_some((index, path))
        })
        .min_by_key(|&(index, _)| index)
        .map(|(_, path)| path.clone())
}

struct Registration {
    manager: Proxy<'static>,
    owner: OwnedUniqueName,
}

async fn bluez_owner(conn: &Connection) -> zbus::Result<OwnedUniqueName> {
    Ok(DBusProxy::new(conn)
        .await?
        .get_name_owner(BusName::try_from(BLUEZ)?)
        .await?)
}

fn advertisement_path() -> ObjectPath<'static> {
    ObjectPath::from_static_str_unchecked(PATH)
}

async fn register(
    address: Option<&Address>,
) -> zbus::Result<Option<(Registration, watch::Receiver<()>)>> {
    let owner = Arc::new(StdMutex::new(None));
    let (release, released) = watch::channel(());
    let conn = builder(address)?
        .serve_at(
            PATH,
            Advertisement {
                owner: Arc::clone(&owner),
                release,
            },
        )?
        .build()
        .await?;
    let bluez = bluez_owner(&conn).await?;
    let objects = ObjectManagerProxy::builder(&conn)
        .destination(bluez.clone())?
        .path("/")?
        .cache_properties(CacheProperties::No)
        .build()
        .await?
        .get_managed_objects()
        .await?;
    let Some(adapter) = powered_adapter(&objects) else {
        return Ok(None);
    };
    let manager: Proxy<'static> = zbus::proxy::Builder::new(&conn)
        .destination(bluez.clone())?
        .path(adapter)?
        .interface(MANAGER)?
        .cache_properties(CacheProperties::No)
        .build()
        .await?;
    *owner.lock().unwrap() = Some(bluez.clone());
    // If RegisterAdvertisement is interrupted before the reply, dropping
    // this connection also retires any registration BlueZ had accepted.
    manager
        .call::<_, _, ()>(
            "RegisterAdvertisement",
            &(advertisement_path(), HashMap::<&str, Value<'_>>::new()),
        )
        .await?;
    Ok(Some((
        Registration {
            manager,
            owner: bluez,
        },
        released,
    )))
}

impl Registration {
    async fn check(&self) -> bool {
        sleep(CHECK).await;
        matches!(
            timeout(CALL_LIMIT, async {
                let count = self.manager.get_property::<u8>("ActiveInstances").await?;
                Ok::<bool, zbus::Error>(
                    count != 0 && bluez_owner(self.manager.connection()).await? == self.owner,
                )
            })
            .await,
            Ok(Ok(true))
        )
    }

    async fn unregister(self) {
        let _ = timeout(
            CALL_LIMIT,
            self.manager
                .call::<_, _, ()>("UnregisterAdvertisement", &(advertisement_path(),)),
        )
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;
    use tokio::{
        io::{AsyncBufReadExt, BufReader},
        sync::{mpsc, Notify},
    };
    use zbus::{fdo::ObjectManager, names::OwnedInterfaceName, zvariant::OwnedValue};

    const HCI0: &str = "/org/bluez/hci0";
    const HCI1: &str = "/org/bluez/hci1";
    const LOGIND: &str = "org.freedesktop.login1";
    const LOGIND_PATH: &str = "/org/freedesktop/login1";
    const LOGIND_MANAGER: &str = "org.freedesktop.login1.Manager";

    struct MockLogind(Arc<Notify>);

    #[zbus::interface(name = "org.freedesktop.login1.Manager")]
    impl MockLogind {
        #[zbus(property)]
        fn preparing_for_sleep(&self) -> bool {
            // A property read means the client's PrepareForSleep match has
            // been installed. Don't race a fixture signal against subscribe.
            self.0.notify_one();
            false
        }
    }

    #[test]
    fn selects_the_lowest_powered_adapter_that_can_advertise() {
        let name = |name: &str| OwnedInterfaceName::try_from(name.to_owned()).unwrap();
        let path = |path: &str| OwnedObjectPath::try_from(path.to_owned()).unwrap();
        let describe = |powered: bool, advertises: bool| {
            let mut interfaces = HashMap::from([(
                name(ADAPTER),
                HashMap::from([("Powered".into(), OwnedValue::from(powered))]),
            )]);
            if advertises {
                interfaces.insert(name(MANAGER), HashMap::new());
            }
            interfaces
        };
        let mut objects = HashMap::from([
            (path(HCI0), describe(false, true)),
            (path(HCI1), describe(true, false)),
            (
                path("/org/bluez/hci1/dev_00_11_22_33_44_55"),
                describe(true, true),
            ),
            (path("/org/bluez/hci10"), describe(true, true)),
        ]);
        assert_eq!(powered_adapter(&objects), Some(path("/org/bluez/hci10")));
        objects.insert(path("/org/bluez/hci2"), describe(true, true));
        assert_eq!(powered_adapter(&objects), Some(path("/org/bluez/hci2")));
        objects.remove(&path("/org/bluez/hci2"));
        objects.remove(&path("/org/bluez/hci10"));
        assert!(powered_adapter(&objects).is_none());
    }

    struct Adapter(bool);

    #[zbus::interface(name = "org.bluez.Adapter1")]
    impl Adapter {
        #[zbus(property)]
        fn powered(&self) -> bool {
            self.0
        }
    }

    #[derive(Clone, Debug, Eq, PartialEq)]
    enum Event {
        Up(OwnedUniqueName),
        Down(OwnedUniqueName),
    }

    struct Manager {
        active: StdMutex<Option<OwnedUniqueName>>,
        events: mpsc::UnboundedSender<Event>,
        reply_gate: Option<Arc<Notify>>,
    }

    #[zbus::interface(name = "org.bluez.LEAdvertisingManager1")]
    impl Manager {
        async fn register_advertisement(
            &self,
            path: ObjectPath<'_>,
            options: HashMap<String, OwnedValue>,
            #[zbus(connection)] conn: &Connection,
            #[zbus(header)] header: zbus::message::Header<'_>,
        ) -> zbus::fdo::Result<()> {
            let sender = header.sender().unwrap().to_owned();
            assert_eq!(path.as_str(), PATH);
            assert!(options.is_empty());
            let props = Proxy::new(
                conn,
                sender.clone(),
                path,
                "org.freedesktop.DBus.Properties",
            )
            .await?;
            let properties: HashMap<String, OwnedValue> = props
                .call("GetAll", &("org.bluez.LEAdvertisement1",))
                .await?;
            assert_eq!(properties.len(), 2);
            assert_eq!(<&str>::try_from(&properties["Type"]).unwrap(), "broadcast");
            let data = HashMap::<u16, OwnedValue>::try_from(
                properties["ManufacturerData"].try_clone().unwrap(),
            )
            .unwrap();
            assert_eq!(data.len(), 1);
            assert_eq!(
                Vec::<u8>::try_from(data[&0x004c].try_clone().unwrap()).unwrap(),
                [0x05, 0x12, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0]
            );
            let sender: OwnedUniqueName = sender.into();
            assert!(self
                .active
                .lock()
                .unwrap()
                .replace(sender.clone())
                .is_none());
            self.events.send(Event::Up(sender)).unwrap();
            if let Some(gate) = &self.reply_gate {
                gate.notified().await;
            }
            Ok(())
        }

        fn unregister_advertisement(
            &self,
            path: ObjectPath<'_>,
            #[zbus(header)] header: zbus::message::Header<'_>,
        ) {
            assert_eq!(path.as_str(), PATH);
            let sender = self.active.lock().unwrap().take().unwrap();
            assert_eq!(header.sender(), Some(sender.inner()));
            self.events.send(Event::Down(sender)).unwrap();
        }

        #[zbus(property)]
        fn active_instances(&self) -> u8 {
            u8::from(self.active.lock().unwrap().is_some())
        }
    }

    async fn mock_bluez(
        address: &Address,
        events: mpsc::UnboundedSender<Event>,
        reply_gate: Option<Arc<Notify>>,
    ) -> Connection {
        builder(Some(address))
            .unwrap()
            .name(BLUEZ)
            .unwrap()
            .serve_at("/", ObjectManager)
            .unwrap()
            .serve_at(HCI0, Adapter(false))
            .unwrap()
            .serve_at(HCI1, Adapter(true))
            .unwrap()
            .serve_at(
                HCI1,
                Manager {
                    active: StdMutex::new(None),
                    events,
                    reply_gate,
                },
            )
            .unwrap()
            .build()
            .await
            .unwrap()
    }

    async fn release(conn: &Connection, sender: OwnedUniqueName) {
        Proxy::new(conn, sender, PATH, "org.bluez.LEAdvertisement1")
            .await
            .unwrap()
            .call::<_, _, ()>("Release", &())
            .await
            .unwrap();
    }

    async fn next_event(events: &mut mpsc::UnboundedReceiver<Event>) -> Event {
        timeout(START_LIMIT + CALL_LIMIT, events.recv())
            .await
            .unwrap()
            .unwrap()
    }

    async fn expect_up(events: &mut mpsc::UnboundedReceiver<Event>) -> OwnedUniqueName {
        match next_event(events).await {
            Event::Up(sender) => sender,
            event => panic!("expected registration, got {event:?}"),
        }
    }

    #[tokio::test]
    #[ignore = "starts a private D-Bus daemon; does not reach BlueZ or logind on the host"]
    async fn private_bus_verifies_advertising_sharing_release_resume_and_cleanup() {
        let runtime = tempfile::tempdir().unwrap();
        let mut daemon = tokio::process::Command::new("/usr/bin/dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .arg(format!(
                "--address=unix:path={}",
                runtime.path().join("bus").display()
            ))
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut stdout = BufReader::new(daemon.stdout.take().unwrap());
        let mut address = String::new();
        assert!(
            timeout(CALL_LIMIT, stdout.read_line(&mut address))
                .await
                .unwrap()
                .unwrap()
                > 0
        );
        let address: Address = address.trim().parse().unwrap();
        let monitoring = Arc::new(Notify::new());
        let logind = builder(Some(&address))
            .unwrap()
            .name(LOGIND)
            .unwrap()
            .serve_at(LOGIND_PATH, MockLogind(monitoring.clone()))
            .unwrap()
            .build()
            .await
            .unwrap();
        let (sent, mut events) = mpsc::unbounded_channel();
        let registry = Mutex::new(Registry::default());
        let receiver = acquire_lease(&registry, Some(address.clone())).await;
        assert!(!receiver.active());
        let bluez = mock_bluez(&address, sent.clone(), None).await;
        let (find, send) = tokio::join!(
            acquire(&registry, Some(address.clone())),
            acquire(&registry, Some(address.clone())),
        );
        let (find, send) = (find.unwrap(), send.unwrap());
        timeout(CALL_LIMIT, monitoring.notified()).await.unwrap();
        let first = expect_up(&mut events).await;
        assert!(Arc::ptr_eq(&find.0, &send.0));
        assert!(Arc::ptr_eq(&receiver.0, &find.0));
        assert!(receiver.active());
        find.stop().await;

        // Another bus client cannot withdraw BlueZ's advertisement.
        release(&logind, first.clone()).await;
        assert!(timeout(Duration::from_millis(120), events.recv())
            .await
            .is_err());
        release(&bluez, first.clone()).await;
        assert_eq!(next_event(&mut events).await, Event::Down(first));
        let second = expect_up(&mut events).await;
        // Up is sent by the mock before the RegisterAdvertisement method
        // returns. In-flight registration is cancelled by disconnect,
        // whereas an established registration is explicitly unregistered.
        timeout(START_LIMIT, send.0.ready.clone().wait_for(|ready| *ready))
            .await
            .unwrap()
            .unwrap();

        let sleep_signal = |value| {
            let logind = &logind;
            async move {
                logind
                    .emit_signal(
                        None::<&str>,
                        LOGIND_PATH,
                        LOGIND_MANAGER,
                        "PrepareForSleep",
                        &value,
                    )
                    .await
                    .unwrap();
            }
        };
        sleep_signal(true).await;
        assert_eq!(next_event(&mut events).await, Event::Down(second));
        assert!(timeout(Duration::from_millis(120), events.recv())
            .await
            .is_err());
        sleep_signal(false).await;
        let third = expect_up(&mut events).await;

        // Replacing BlueZ's well-known owner doesn't keep the stale
        // advertisement (or route its cleanup through the new owner).
        bluez.release_name(BLUEZ).await.unwrap();
        let new_bluez = mock_bluez(&address, sent.clone(), None).await;
        assert_eq!(next_event(&mut events).await, Event::Down(third));
        let fourth = expect_up(&mut events).await;
        // The mock emits Up before its method reply reaches the worker.
        timeout(START_LIMIT, send.0.ready.clone().wait_for(|ready| *ready))
            .await
            .unwrap()
            .unwrap();
        send.stop().await;
        assert!(timeout(Duration::from_millis(120), events.recv())
            .await
            .is_err());
        receiver.stop().await;
        assert_eq!(next_event(&mut events).await, Event::Down(fourth));

        // A cancelled operation may just drop its lease. The next one
        // waits for cleanup and still obtains exactly one registration.
        let cancelled = acquire(&registry, Some(address.clone())).await.unwrap();
        let fifth = expect_up(&mut events).await;
        drop(cancelled);
        let final_wake = acquire(&registry, Some(address.clone())).await.unwrap();
        assert_eq!(next_event(&mut events).await, Event::Down(fifth));
        let sixth = expect_up(&mut events).await;
        final_wake.stop().await;
        assert_eq!(next_event(&mut events).await, Event::Down(sixth));
        new_bluez.release_name(BLUEZ).await.unwrap();

        // If BlueZ accepts the advertisement but hasn't replied, a caller
        // abandoning Find must still disconnect its D-Bus advertiser.
        let reply_gate = Arc::new(Notify::new());
        let delayed = mock_bluez(&address, sent, Some(reply_gate.clone())).await;
        let client = {
            let start = acquire(&registry, Some(address));
            tokio::pin!(start);
            tokio::select! {
                _ = &mut start => panic!("registration completed without a reply"),
                client = expect_up(&mut events) => client,
            }
        };
        let bus = DBusProxy::new(&delayed).await.unwrap();
        timeout(CALL_LIMIT, async {
            while bus
                .name_has_owner(BusName::try_from(client.as_str()).unwrap())
                .await
                .unwrap()
            {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        reply_gate.notify_one();
        daemon.kill().await.unwrap();
    }
}

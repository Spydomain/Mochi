//! Session-only display idle policy. No connection is opened until a user
//! enables Awake. Each lease owns its connection; loss or exit releases it.

use std::{collections::HashMap, io, thread, time::Duration};

use futures_util::StreamExt;
use mochi_native::Awake;
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::{Instant, interval_at, timeout},
};
use zbus::{
    Connection, Error, Message, Proxy,
    connection::Builder,
    fdo::DBusProxy,
    names::{BusName, OwnedUniqueName},
    proxy::CacheProperties,
    zvariant::{OwnedObjectPath, OwnedValue, Value},
};

const SCREEN: &str = "org.freedesktop.ScreenSaver";
const SCREEN_PATH: &str = "/org/freedesktop/ScreenSaver";
const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const INHIBIT: &str = "org.freedesktop.portal.Inhibit";
const REQUEST: &str = "org.freedesktop.portal.Request";
const IDLE_ONLY: u32 = 8;
const LIMIT: Duration = Duration::from_secs(2);
const PORTAL_LIMIT: Duration = Duration::from_secs(8);

pub struct Driver {
    commands: mpsc::Sender<bool>,
    status: watch::Receiver<Awake>,
    shutdown: Option<oneshot::Sender<()>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Driver {
    pub fn start() -> io::Result<Self> {
        Self::with_address(None)
    }

    fn with_address(address: Option<String>) -> io::Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (commands, input) = mpsc::channel(1);
        let (output, status) = watch::channel(Awake::Off);
        let (shutdown, stop) = oneshot::channel();
        let thread = thread::Builder::new()
            .name("mochi-awake".into())
            .spawn(move || {
                runtime.block_on(async move {
                    tokio::select! {
                        _ = stop => {}
                        _ = run(input, output, address.as_deref()) => {}
                    }
                });
            })?;
        Ok(Self {
            commands,
            status,
            shutdown: Some(shutdown),
            thread: Some(thread),
        })
    }

    pub fn request(&self, enabled: bool) -> bool {
        self.commands.try_send(enabled).is_ok()
    }

    pub fn updated(&mut self) -> Option<Awake> {
        match self.status.has_changed() {
            Ok(false) => None,
            Ok(true) => Some(*self.status.borrow_and_update()),
            Err(_) => Some(Awake::Unavailable),
        }
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        self.shutdown.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

enum Control {
    Screen(u32),
    Portal(OwnedObjectPath),
}

struct Lease {
    bus: Connection,
    owner: OwnedUniqueName,
    control: Control,
}

impl Lease {
    async fn owner_still_present(&self) -> bool {
        let name = match self.control {
            Control::Screen(_) => SCREEN,
            Control::Portal(_) => PORTAL,
        };
        let check = async {
            let proxy = DBusProxy::new(&self.bus).await?;
            let owner = proxy.get_name_owner(BusName::try_from(name)?).await?;
            Ok::<bool, Error>(owner == self.owner)
        };
        matches!(timeout(LIMIT, check).await, Ok(Ok(true)))
    }

    async fn release(self) {
        let owner = self.owner.as_str();
        let release = async {
            match &self.control {
                Control::Screen(cookie) => {
                    self.bus
                        .call_method(Some(owner), SCREEN_PATH, Some(SCREEN), "UnInhibit", cookie)
                        .await
                }
                Control::Portal(path) => {
                    self.bus
                        .call_method(Some(owner), path.as_str(), Some(REQUEST), "Close", &())
                        .await
                }
            }
        };
        let _ = timeout(LIMIT, release).await;
        // The dedicated connection is the fallback cleanup even when the
        // desktop doesn't respond to UnInhibit or the request no longer exists.
        let _ = timeout(LIMIT, self.bus.close()).await;
    }
}

async fn bus(address: Option<&str>) -> zbus::Result<Connection> {
    match address {
        Some(address) => Builder::address(address)?.build().await,
        None => Builder::session()?.build().await,
    }
}

fn reply_owner(reply: &Message) -> zbus::Result<OwnedUniqueName> {
    reply
        .header()
        .sender()
        .map(|name| name.to_owned().into())
        .ok_or(Error::MissingField)
}

fn portal_path(sender: &str, token: &str) -> String {
    let sender = sender.trim_start_matches(':').replace('.', "_");
    format!("{PORTAL_PATH}/request/{sender}/{token}")
}

fn unavailable(error: &Error) -> bool {
    matches!(error, Error::MethodError(name, _, _) if
    matches!(name.as_str(),
        "org.freedesktop.DBus.Error.ServiceUnknown"
        | "org.freedesktop.DBus.Error.NameHasNoOwner"
        | "org.freedesktop.DBus.Error.UnknownInterface"
        | "org.freedesktop.DBus.Error.UnknownObject"
        | "org.freedesktop.DBus.Error.UnknownMethod"
        | "org.freedesktop.DBus.Error.NotSupported"
    ))
}

async fn acquire(address: Option<&str>) -> Result<Lease, String> {
    let reason = "Keep screen awake";
    let first = async {
        let bus = bus(address).await?;
        let reply = bus
            .call_method(
                Some(SCREEN),
                SCREEN_PATH,
                Some(SCREEN),
                "Inhibit",
                &("Mochi", reason),
            )
            .await?;
        let owner = reply_owner(&reply)?;
        let cookie = reply.body().deserialize::<u32>()?;
        Ok::<_, Error>(Lease {
            bus,
            owner,
            control: Control::Screen(cookie),
        })
    };
    match timeout(LIMIT, first).await {
        Ok(Ok(lease)) => return Ok(lease),
        Ok(Err(error)) if unavailable(&error) => {}
        Ok(Err(error)) => return Err(error.to_string()),
        Err(_) => return Err("Desktop idle request timed out.".into()),
    }
    // One owner per attempt. The portal is only tried if the first service
    // explicitly cannot handle the call, never after rejection or timeout.
    let fallback = async {
        let bus = bus(address).await?;
        let sender = bus.unique_name().ok_or(Error::MissingField)?;
        let random = getrandom::u64().map_err(|err| Error::Failure(err.to_string()))?;
        let token = format!("mochi_{random:016x}");
        let expected = portal_path(sender.as_str(), &token);
        let request = zbus::proxy::Builder::<Proxy<'_>>::new(&bus)
            .destination(PORTAL)?
            .path(expected.as_str())?
            .interface(REQUEST)?
            .cache_properties(CacheProperties::No)
            .build()
            .await?;
        // Subscribe before asking: the permission result can arrive before
        // the method's return. A request handle alone is not a grant.
        let mut response = request.receive_signal("Response").await?;
        let options = HashMap::from([
            ("reason", Value::from(reason)),
            ("handle_token", Value::from(token.as_str())),
        ]);
        let reply = bus
            .call_method(
                Some(PORTAL),
                PORTAL_PATH,
                Some(INHIBIT),
                "Inhibit",
                &("", IDLE_ONLY, options),
            )
            .await?;
        let owner = reply_owner(&reply)?;
        let path = reply.body().deserialize::<OwnedObjectPath>()?;
        if path.as_str() != expected {
            return Err(Error::Failure("Unexpected idle request handle.".into()));
        }
        let reply = response.next().await.ok_or(Error::MissingField)?;
        let (code, _): (u32, HashMap<String, OwnedValue>) = reply.body().deserialize()?;
        if reply_owner(&reply)? != owner || code != 0 {
            return Err(Error::Failure(
                "The desktop did not allow idle inhibition.".into(),
            ));
        }
        drop(response);
        drop(request);
        Ok::<_, Error>(Lease {
            bus,
            owner,
            control: Control::Portal(path),
        })
    };
    timeout(PORTAL_LIMIT, fallback)
        .await
        .map_err(|_| "Desktop idle request timed out.".to_owned())?
        .map_err(|error| error.to_string())
}

async fn run(mut input: mpsc::Receiver<bool>, status: watch::Sender<Awake>, address: Option<&str>) {
    let period = Duration::from_secs(2);
    let mut health = interval_at(Instant::now() + period, period);
    health.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut lease: Option<Lease> = None;
    loop {
        tokio::select! {
            biased;
            request = input.recv() => match request {
                None => break,
                Some(true) => {
                    let next = if lease.is_some() {
                        Awake::On
                    } else {
                        match acquire(address).await {
                            Ok(new) => {
                                lease = Some(new);
                                Awake::On
                            }
                            Err(error) => {
                                eprintln!("Mochi: Awake is unavailable: {error}");
                                Awake::Unavailable
                            }
                        }
                    };
                    status.send_replace(next);
                }
                Some(false) => {
                    if let Some(old) = lease.take() {
                        old.release().await;
                    }
                    status.send_replace(Awake::Off);
                }
            },
            _ = health.tick(), if lease.is_some() => {
                if let Some(active) = &lease
                    && !active.owner_still_present().await
                {
                    if let Some(old) = lease.take() {
                        old.release().await;
                    }
                    status.send_replace(Awake::Unavailable);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;
    use tokio::{
        io::{AsyncBufReadExt, BufReader},
        process::Command,
    };

    const WAIT: Duration = Duration::from_secs(6);
    const COOKIE: u32 = 317;

    #[derive(Debug, PartialEq, Eq)]
    enum Event {
        ScreenOn(String),
        ScreenOff(String),
        PortalOn,
        PortalOff,
    }

    struct Screen {
        events: mpsc::UnboundedSender<Event>,
        denied: bool,
    }

    #[zbus::interface(name = "org.freedesktop.ScreenSaver")]
    impl Screen {
        fn inhibit(
            &self,
            app: &str,
            reason: &str,
            #[zbus(header)] header: zbus::message::Header<'_>,
        ) -> zbus::fdo::Result<u32> {
            assert_eq!((app, reason), ("Mochi", "Keep screen awake"));
            if self.denied {
                return Err(zbus::fdo::Error::AccessDenied("Denied by test".into()));
            }
            let sender = header.sender().unwrap().to_string();
            self.events.send(Event::ScreenOn(sender)).unwrap();
            Ok(COOKIE)
        }

        fn un_inhibit(&self, cookie: u32, #[zbus(header)] header: zbus::message::Header<'_>) {
            assert_eq!(cookie, COOKIE);
            let sender = header.sender().unwrap().to_string();
            self.events.send(Event::ScreenOff(sender)).unwrap();
        }
    }

    struct Portal {
        events: mpsc::UnboundedSender<Event>,
        response: u32,
    }

    #[zbus::interface(name = "org.freedesktop.portal.Inhibit")]
    impl Portal {
        async fn inhibit(
            &self,
            window: &str,
            flags: u32,
            options: HashMap<String, OwnedValue>,
            #[zbus(header)] header: zbus::message::Header<'_>,
            #[zbus(connection)] bus: &Connection,
        ) -> OwnedObjectPath {
            assert!(window.is_empty());
            assert_eq!(flags, IDLE_ONLY);
            assert_eq!(
                <&str>::try_from(&options["reason"]).unwrap(),
                "Keep screen awake"
            );
            let token = <&str>::try_from(&options["handle_token"]).unwrap();
            let sender = header.sender().unwrap().as_str();
            let path = OwnedObjectPath::try_from(portal_path(sender, token)).unwrap();
            if self.response == 0 {
                bus.object_server()
                    .at(&path, Request(self.events.clone()))
                    .await
                    .unwrap();
            }
            bus.emit_signal(
                Some(sender),
                &path,
                REQUEST,
                "Response",
                &(self.response, HashMap::<String, OwnedValue>::new()),
            )
            .await
            .unwrap();
            self.events.send(Event::PortalOn).unwrap();
            path
        }
    }

    struct Request(mpsc::UnboundedSender<Event>);

    #[zbus::interface(name = "org.freedesktop.portal.Request")]
    impl Request {
        fn close(&self) {
            self.0.send(Event::PortalOff).unwrap();
        }
    }

    async fn screen(
        address: &str,
        events: mpsc::UnboundedSender<Event>,
        denied: bool,
    ) -> Connection {
        Builder::address(address)
            .unwrap()
            .name(SCREEN)
            .unwrap()
            .serve_at(SCREEN_PATH, Screen { events, denied })
            .unwrap()
            .build()
            .await
            .unwrap()
    }

    async fn portal(
        address: &str,
        events: mpsc::UnboundedSender<Event>,
        response: u32,
    ) -> Connection {
        Builder::address(address)
            .unwrap()
            .name(PORTAL)
            .unwrap()
            .serve_at(PORTAL_PATH, Portal { events, response })
            .unwrap()
            .build()
            .await
            .unwrap()
    }

    async fn next(events: &mut mpsc::UnboundedReceiver<Event>) -> Event {
        timeout(WAIT, events.recv()).await.unwrap().unwrap()
    }

    async fn expect(driver: &mut Driver, expected: Awake) {
        timeout(WAIT, driver.status.wait_for(|value| *value == expected))
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    #[ignore = "uses an isolated dbus-daemon and does not change host idle policy"]
    async fn private_bus_awake_releases_on_click_exit_and_desktop_loss() {
        let temp = tempfile::tempdir().unwrap();
        let address = format!("unix:path={}", temp.path().join("idle-bus").display());
        let mut daemon = Command::new("/usr/bin/dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .arg(format!("--address={address}"))
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut reported = String::new();
        let mut stdout = BufReader::new(daemon.stdout.take().unwrap());
        assert!(
            timeout(WAIT, stdout.read_line(&mut reported))
                .await
                .unwrap()
                .unwrap()
                > 0
        );
        let (tx, mut events) = mpsc::unbounded_channel();
        let desktop = screen(&address, tx.clone(), false).await;
        let portal_accepts = portal(&address, tx.clone(), 0).await;
        let mut driver = Driver::with_address(Some(address.clone())).unwrap();
        assert_eq!(*driver.status.borrow(), Awake::Off);
        assert!(
            timeout(Duration::from_millis(100), events.recv())
                .await
                .is_err()
        );

        assert!(driver.request(true));
        let Event::ScreenOn(sender) = next(&mut events).await else {
            panic!("expected ScreenSaver")
        };
        expect(&mut driver, Awake::On).await;
        assert!(driver.request(false));
        assert_eq!(next(&mut events).await, Event::ScreenOff(sender));
        expect(&mut driver, Awake::Off).await;

        assert!(driver.request(true));
        let Event::ScreenOn(lost) = next(&mut events).await else {
            panic!("expected ScreenSaver")
        };
        expect(&mut driver, Awake::On).await;
        desktop.release_name(SCREEN).await.unwrap();
        assert_eq!(next(&mut events).await, Event::ScreenOff(lost));
        expect(&mut driver, Awake::Unavailable).await;
        assert!(
            timeout(Duration::from_millis(100), events.recv())
                .await
                .is_err()
        );

        let denied = screen(&address, tx.clone(), true).await;
        let mut rejecting = Driver::with_address(Some(address.clone())).unwrap();
        assert!(rejecting.request(true));
        expect(&mut rejecting, Awake::Unavailable).await;
        // AccessDenied must not fall through to the optional portal.
        assert!(
            timeout(Duration::from_millis(100), events.recv())
                .await
                .is_err()
        );
        denied.release_name(SCREEN).await.unwrap();

        let mut via_portal = Driver::with_address(Some(address.clone())).unwrap();
        assert!(via_portal.request(true));
        assert_eq!(next(&mut events).await, Event::PortalOn);
        expect(&mut via_portal, Awake::On).await;
        assert!(via_portal.request(false));
        assert_eq!(next(&mut events).await, Event::PortalOff);
        expect(&mut via_portal, Awake::Off).await;
        portal_accepts.release_name(PORTAL).await.unwrap();
        let _portal_denies = portal(&address, tx.clone(), 2).await;
        assert!(via_portal.request(true));
        assert_eq!(next(&mut events).await, Event::PortalOn);
        expect(&mut via_portal, Awake::Unavailable).await;

        let desktop = screen(&address, tx, false).await;
        let proxy = DBusProxy::new(&desktop).await.unwrap();
        let mut exit = Driver::with_address(Some(address)).unwrap();
        assert!(exit.request(true));
        let Event::ScreenOn(sender) = next(&mut events).await else {
            panic!("expected ScreenSaver")
        };
        expect(&mut exit, Awake::On).await;
        let name = BusName::try_from(sender.as_str()).unwrap();
        assert!(proxy.name_has_owner(name.clone()).await.unwrap());
        drop(exit);
        timeout(WAIT, async {
            while proxy.name_has_owner(name.clone()).await.unwrap() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        daemon.kill().await.unwrap();
    }
}

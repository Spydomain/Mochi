//! Read-only Wayland check: distinguish active input from suppressed idle.
//! This does not acquire an inhibitor or turn off, lock, or suspend anything.

#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use std::time::{Duration, Instant};

    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use wayland_client::{
        Connection, Dispatch, QueueHandle, delegate_noop,
        globals::{GlobalListContents, registry_queue_init},
        protocol::{wl_registry::WlRegistry, wl_seat::WlSeat},
    };
    use wayland_protocols::ext::idle_notify::v1::client::{
        ext_idle_notification_v1::{Event, ExtIdleNotificationV1},
        ext_idle_notifier_v1::ExtIdleNotifierV1,
    };

    #[derive(Default)]
    struct Observer {
        effective: bool,
        raw: bool,
    }
    impl Dispatch<WlRegistry, GlobalListContents> for Observer {
        fn event(
            _: &mut Self,
            _: &WlRegistry,
            _: <WlRegistry as wayland_client::Proxy>::Event,
            _: &GlobalListContents,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }
    delegate_noop!(Observer: ignore WlSeat);
    delegate_noop!(Observer: ignore ExtIdleNotifierV1);
    impl Dispatch<ExtIdleNotificationV1, bool> for Observer {
        fn event(
            state: &mut Self,
            _: &ExtIdleNotificationV1,
            event: Event,
            raw: &bool,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if matches!(event, Event::Idled) {
                if *raw {
                    state.raw = true;
                } else {
                    state.effective = true;
                }
            }
        }
    }

    let conn = Connection::connect_to_env()?;
    let (globals, mut queue) = registry_queue_init::<Observer>(&conn)?;
    let qh = queue.handle();
    let seat: WlSeat = globals.bind(&qh, 1..=1, ())?;
    let notifier: ExtIdleNotifierV1 = globals.bind(&qh, 2..=2, ())?;
    let _effective = notifier.get_idle_notification(3000, &seat, &qh, false);
    let _raw = notifier.get_input_idle_notification(3000, &seat, &qh, true);
    queue.flush()?;
    let mut state = Observer::default();
    let deadline = Instant::now() + Duration::from_secs(7);
    while Instant::now() < deadline && !(state.raw && state.effective) {
        queue.dispatch_pending(&mut state)?;
        if let Some(read) = queue.prepare_read() {
            let wait = Timespec {
                tv_sec: 0,
                tv_nsec: 250_000_000,
            };
            let fd = read.connection_fd();
            let mut fds = [PollFd::new(&fd, PollFlags::IN)];
            if poll(&mut fds, Some(&wait))? > 0 && fds[0].revents().contains(PollFlags::IN) {
                read.read()?;
            }
        }
    }
    println!(
        "Input idle: {}; desktop idle: {}.",
        state.raw, state.effective
    );
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("This diagnostic requires a Wayland session.");
}

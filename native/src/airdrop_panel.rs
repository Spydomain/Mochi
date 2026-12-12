//! Native AirDrop panel layout and click routing. No operating system actions
//! happen here; the window hands an exact, currently visible action to Rust.

use mochi_airdrop::{Discovery, Incoming, Outbound, Peer, Status, Transfer};

use crate::{
    BoxRect, CARD_COLOR, Canvas, DIM, INK, TextStyle, agents::Activity, dot, label, mascot,
    rounded, short, text,
};

const TEAL: [u8; 3] = [0x6e, 0xe7, 0xd6];
const BUTTON: [u8; 3] = [0x17, 0x34, 0x33];
const BLUE: [u8; 3] = [0x8a, 0xc6, 0xff];
const VISIBLE_PEERS: usize = 2;
const CONSENT_X: f32 = 145.0;
const CONSENT_SENDER: TextStyle = TextStyle::ui(14.0, 600, INK);
const CONSENT_DETAIL: TextStyle = TextStyle::ui(12.0, 400, DIM);

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Snapshot {
    pub status: Option<Status>,
    pub discovery: Discovery,
    pub peers: Vec<Peer>,
    pub incoming: Option<Incoming>,
    pub transfer: Option<Transfer>,
    pub outbound: Option<Outbound>,
    pub command: Option<Command>,
    pub control: bool,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Command {
    Power(bool),
    Find(bool),
    Send(String),
    Consent { id: String, accept: bool },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Action {
    Open,
    Done,
    Settings,
    Perform(Command),
}

impl Snapshot {
    pub fn receiving(&self) -> bool {
        self.status.as_ref().is_some_and(|s| s.receiving)
    }

    pub fn visible(&self) -> bool {
        self.status.as_ref().is_some_and(|s| s.visible)
    }

    fn incoming_busy(&self) -> bool {
        self.incoming.is_some()
            || self
                .transfer
                .as_ref()
                .is_some_and(|t| matches!(t.state.as_str(), "receiving" | "verifying"))
    }

    // Immediately rechecked by the worker before dispatch. In particular
    // another agent/recipient cannot inherit a press on a row which moved.
    pub fn allows(&self, command: &Command) -> bool {
        if !self.control {
            return false;
        }
        match command {
            Command::Power(false) => {
                self.receiving() && !matches!(self.command, Some(Command::Power(_)))
            }
            Command::Power(true) => {
                self.command.is_none()
                    && self
                        .status
                        .as_ref()
                        .is_some_and(|s| s.installed && !s.receiving && !s.start_blocked)
            }
            Command::Find(enable) => {
                self.command.is_none()
                    && self.visible()
                    && !self.incoming_busy()
                    && *enable != self.discovery.running
            }
            Command::Send(id) => {
                self.command.is_none()
                    && self.visible()
                    && !self.incoming_busy()
                    && self.peers.iter().any(|peer| {
                        &peer.mac == id
                            && peer
                                .name
                                .as_ref()
                                .is_some_and(|name| !name.trim().is_empty())
                            && peer.connection.is_none()
                    })
            }
            Command::Consent { id, accept } => {
                self.command.is_none()
                    && self.visible()
                    && self.incoming.as_ref().is_some_and(|req| {
                        &req.id == id
                            && (!accept
                                || (fully_displayed(&req.sender, 42)
                                    && fully_displayed(&req.detail, 46)))
                    })
            }
        }
    }

    fn message(&self) -> (&str, [u8; 3]) {
        if let Some(message) = &self.error {
            return (message, [0xff, 0x9d, 0xa6]);
        }
        if let Some(Command::Power(enable)) = self.command {
            return (
                if enable {
                    "AirDrop is turning on…"
                } else {
                    "Turning off…"
                },
                INK,
            );
        }
        if let Some(transfer) = &self.transfer {
            if let Some(message) = transfer.message.as_deref() {
                return (message, INK);
            }
            if transfer.state == "receiving" {
                return ("Receiving from iPhone", BLUE);
            }
            if transfer.state == "verifying" {
                return ("Verifying received files…", BLUE);
            }
        }
        if let Some(outgoing) = &self.outbound {
            let phase = match outgoing.phase.as_str() {
                "choosing" => "Choose files to send…",
                "asking" => "Accept the transfer on your iPhone.",
                "sending" => "Sending to iPhone…",
                "complete" => "The iPhone confirmed delivery.",
                _ => "Checking the iPhone connection…",
            };
            return (phase, BLUE);
        }
        if self.discovery.running || matches!(self.command, Some(Command::Find(true))) {
            return (
                "Finding nearby devices · keep the iPhone unlocked in Everyone mode.",
                INK,
            );
        }
        if let Some(message) = self
            .status
            .as_ref()
            .and_then(|status| status.message.as_deref())
        {
            return (message, INK);
        }
        if self.status.is_none() {
            return ("Checking the AirDrop radio…", DIM);
        }
        if self.visible() {
            ("Receiver running · ready for an iPhone", INK)
        } else {
            ("Off · turn on to receive from an iPhone", INK)
        }
    }
}

fn fully_displayed(text: &str, limit: usize) -> bool {
    !text.trim().is_empty()
        && text.chars().count() <= limit
        && !text.chars().any(|ch| {
            ch.is_control() || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}

pub struct Panel<'a> {
    pub snapshot: &'a Snapshot,
    pub open: bool,
    pub incoming: bool,
    pub page: usize,
}

#[derive(Clone)]
struct Button {
    rect: BoxRect,
    title: &'static str,
    action: Action,
}

fn button(x: f32, y: f32, w: f32, title: &'static str, action: Action) -> Button {
    Button {
        rect: BoxRect::new(x, y, w, 24.0),
        title,
        action,
    }
}

impl Panel<'_> {
    pub fn height(&self) -> u32 {
        if self.incoming {
            182
        } else if self.open {
            168 + 34 * self.snapshot.peers.len().min(VISIBLE_PEERS) as u32
        } else {
            160
        }
    }

    pub fn effective_page(&self) -> usize {
        self.page
            .min(self.snapshot.peers.len().saturating_sub(1) / VISIBLE_PEERS)
    }

    fn page_peers(&self) -> impl Iterator<Item = &Peer> {
        self.snapshot
            .peers
            .iter()
            .skip(self.effective_page() * VISIBLE_PEERS)
            .take(VISIBLE_PEERS)
    }

    fn buttons(&self, w: f32) -> Vec<Button> {
        if w < 480.0 {
            return Vec::new();
        }
        let state = self.snapshot;
        if self.incoming {
            let Some(request) = &state.incoming else {
                return Vec::new();
            };
            return [("Decline", false, 145.0), ("Accept", true, 225.0)]
                .into_iter()
                .map(|(label, accept, x)| {
                    button(
                        x,
                        123.0,
                        72.0,
                        label,
                        Action::Perform(Command::Consent {
                            id: request.id.clone(),
                            accept,
                        }),
                    )
                })
                .collect();
        }
        if !self.open {
            return vec![button(w - 98.0, 13.0, 70.0, "AirDrop", Action::Open)];
        }
        let mut buttons = vec![
            button(w - 68.0, 21.0, 48.0, "Done", Action::Done),
            button(
                122.0,
                self.height() as f32 - 36.0,
                76.0,
                if state.receiving() {
                    "Turn off"
                } else {
                    "Turn on"
                },
                Action::Perform(Command::Power(!state.receiving())),
            ),
        ];
        if state.receiving() {
            buttons.push(button(
                205.0,
                self.height() as f32 - 36.0,
                92.0,
                if state.discovery.running {
                    "Stop finding"
                } else {
                    "Find iPhone"
                },
                Action::Perform(Command::Find(!state.discovery.running)),
            ));
        }
        buttons.push(button(
            if state.receiving() { 304.0 } else { 205.0 },
            self.height() as f32 - 36.0,
            141.0,
            "Save folder & name ↗",
            Action::Settings,
        ));
        for (row, peer) in self.page_peers().enumerate() {
            buttons.push(button(
                w - 85.0,
                126.0 + row as f32 * 34.0,
                62.0,
                if peer.name.is_some() {
                    "Send"
                } else {
                    "Checking…"
                },
                Action::Perform(Command::Send(peer.mac.clone())),
            ));
        }
        buttons
    }

    pub fn hit(&self, width: u32, x: f64, y: f64) -> Option<Action> {
        self.hit_scaled(width, x, y, 1.0)
    }

    pub fn hit_scaled(&self, width: u32, x: f64, y: f64, scale: f32) -> Option<Action> {
        let w = width.min(crate::EXPANDED_WIDTH);
        let local_x = x - f64::from((width - w) / 2);
        self.buttons(w as f32).into_iter().find_map(|button| {
            (button.rect.contains(local_x, y) && self.allowed(&button.action, w as f32, scale))
                .then_some(button.action)
        })
    }

    fn allowed(&self, action: &Action, width: f32, scale: f32) -> bool {
        match action {
            Action::Perform(command @ Command::Consent { accept: true, .. }) => {
                self.snapshot.allows(command)
                    && self.snapshot.incoming.as_ref().is_some_and(|req| {
                        let available = width - CONSENT_X - 24.0;
                        text::fits(&req.sender, CONSENT_SENDER, available, scale)
                            && text::fits(&req.detail, CONSENT_DETAIL, available, scale)
                    })
            }
            Action::Perform(command) => self.snapshot.allows(command),
            _ => true,
        }
    }

    pub(crate) fn draw(&self, frame: &mut Canvas, x: f32, w: f32, santa: bool) {
        if w < 480.0 {
            return;
        }
        let state = self.snapshot;
        if self.open || self.incoming {
            let panel_height = self.height() as f32;
            rounded(
                frame,
                BoxRect::new(x + 10.0, 8.0, w - 20.0, panel_height - 18.0),
                19.0,
                [0x22, 0x46, 0x43],
            );
            rounded(
                frame,
                BoxRect::new(x + 11.0, 9.0, w - 22.0, panel_height - 20.0),
                18.0,
                CARD_COLOR,
            );
            mascot::draw(
                frame,
                x + if self.incoming { 66.0 } else { 58.0 },
                panel_height / 2.0,
                50.0,
                santa,
                None,
                Activity::Idle,
            );
        }
        if let Some(req) = state.incoming.as_ref().filter(|_| self.incoming) {
            label(
                frame,
                "Incoming AirDrop",
                x + 145.0,
                31.0,
                TextStyle::ui(17.0, 600, BLUE),
            );
            text::fitted(
                &mut frame.pixels,
                frame.scale,
                &req.sender,
                (x + CONSENT_X, 60.0),
                CONSENT_SENDER,
                w - CONSENT_X - 24.0,
            );
            text::fitted(
                &mut frame.pixels,
                frame.scale,
                &req.detail,
                (x + CONSENT_X, 85.0),
                CONSENT_DETAIL,
                w - CONSENT_X - 24.0,
            );
        } else if self.open {
            label(
                frame,
                "AirDrop",
                x + 122.0,
                23.0,
                TextStyle::ui(17.0, 700, TEAL),
            );
            let (message, color) = state.message();
            for (row, line) in wrap(message, if w >= 600.0 { 61 } else { 42 })
                .iter()
                .take(2)
                .enumerate()
            {
                label(
                    frame,
                    line,
                    x + 122.0,
                    51.0 + row as f32 * 16.0,
                    TextStyle::ui(12.0, 600, color),
                );
            }
            if !state.control {
                label(
                    frame,
                    "Read-only preview · radio and transfers are unchanged.",
                    x + 122.0,
                    88.0,
                    TextStyle::ui(11.0, 400, DIM),
                );
            } else if let Some(directory) =
                state.status.as_ref().and_then(|s| s.directory.as_deref())
            {
                label(
                    frame,
                    short(&format!("Saves to {directory}"), 50),
                    x + 122.0,
                    88.0,
                    TextStyle::ui(11.0, 400, DIM),
                );
            }
            if let Some(progress) = progress(state) {
                rounded(
                    frame,
                    BoxRect::new(x + 122.0, 105.0, w - 150.0, 6.0),
                    3.0,
                    BUTTON,
                );
                if progress > 0.0 {
                    let width = (w - 150.0) * progress;
                    rounded(
                        frame,
                        BoxRect::new(x + 122.0, 105.0, width, 6.0),
                        3.0_f32.min(width / 2.0),
                        BLUE,
                    );
                }
            }
            for (row, peer) in self.page_peers().enumerate() {
                let y = 122.0 + row as f32 * 34.0;
                rounded(
                    frame,
                    BoxRect::new(x + 122.0, y, w - 142.0, 31.0),
                    10.0,
                    [0x19, 0x25, 0x25],
                );
                label(
                    frame,
                    short(
                        peer.name
                            .as_deref()
                            .unwrap_or("AirDrop device · checking connection"),
                        36,
                    ),
                    x + 132.0,
                    y + 7.0,
                    TextStyle::ui(12.0, 400, INK),
                );
            }
        }
        for b in self.buttons(w) {
            let enabled = self.allowed(&b.action, w, frame.scale);
            let mut rect = b.rect;
            rect.x += x;
            if b.action != Action::Done {
                rounded(frame, rect, 12.0, if enabled { BUTTON } else { CARD_COLOR });
            }
            let mut left = rect.x + 8.0;
            if b.action == Action::Open {
                dot(
                    frame,
                    left + 4.0,
                    rect.y + 12.0,
                    3.0,
                    if state.visible() { TEAL } else { DIM },
                );
                left += 12.0;
            }
            text::fitted(
                &mut frame.pixels,
                frame.scale,
                &mochi_i18n::t(b.title),
                (left, rect.y + 4.0),
                TextStyle::ui(
                    11.0,
                    600,
                    if enabled && b.action != Action::Done {
                        TEAL
                    } else {
                        DIM
                    },
                ),
                rect.x + rect.w - left - 6.0,
            );
        }
    }
}

fn wrap(message: &str, columns: usize) -> Vec<String> {
    let mut result = vec![String::new()];
    for word in message.split_whitespace() {
        let word = short(word, columns);
        let line = result.last_mut().unwrap();
        if line.chars().count() + word.chars().count() + 1 > columns && !line.is_empty() {
            result.push(word.into());
        } else {
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(word);
        }
        if result.len() == 3 {
            break;
        }
    }
    result
}

fn progress(state: &Snapshot) -> Option<f32> {
    let (bytes, total, complete) = if let Some(tx) = &state.outbound {
        (tx.sent_bytes, tx.total_bytes, tx.phase == "complete")
    } else {
        let rx = state.transfer.as_ref()?;
        (rx.received_bytes, rx.total_bytes, rx.state == "complete")
    };
    if complete {
        return Some(1.0);
    }
    let total = total.filter(|total| *total != 0)?;
    Some((bytes? as f64 / total as f64).clamp(0.0, 0.99) as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consent_buttons_distinguish_fit_from_character_count() {
        let mut snapshot = Snapshot {
            control: true,
            status: Some(Status {
                installed: true,
                receiving: true,
                visible: true,
                ..Default::default()
            }),
            incoming: Some(Incoming {
                id: "a".repeat(32),
                sender: "W".repeat(42),
                detail: "Photo.png".into(),
            }),
            ..Default::default()
        };
        fn panel(snapshot: &Snapshot) -> Panel<'_> {
            Panel {
                snapshot,
                open: true,
                incoming: true,
                page: 0,
            }
        }
        assert_eq!(panel(&snapshot).hit_scaled(560, 234.0, 130.0, 1.25), None);
        assert!(matches!(
            panel(&snapshot).hit_scaled(560, 153.0, 130.0, 1.25),
            Some(Action::Perform(Command::Consent { accept: false, .. }))
        ));
        snapshot.incoming.as_mut().unwrap().sender = "iPhone".into();
        assert!(matches!(
            panel(&snapshot).hit_scaled(560, 234.0, 130.0, 1.25),
            Some(Action::Perform(Command::Consent { accept: true, .. }))
        ));
    }

    fn visible() -> Snapshot {
        Snapshot {
            control: true,
            status: Some(Status {
                installed: true,
                receiving: true,
                visible: true,
                ..Status::default()
            }),
            ..Snapshot::default()
        }
    }

    #[test]
    fn gated_actions_do_not_control_a_running_legacy_app() {
        let state = Snapshot {
            control: false,
            ..visible()
        };
        assert!(!state.allows(&Command::Power(false)));
        assert!(!state.allows(&Command::Find(true)));
        assert!(!state.allows(&Command::Consent {
            id: "someone-elses-request".into(),
            accept: true
        }));
        let panel = Panel {
            snapshot: &state,
            open: false,
            incoming: false,
            page: 0,
        };
        assert_eq!(panel.hit(720, 597.0, 24.0), Some(Action::Open));
    }

    #[test]
    fn buttons_use_exact_named_peers_not_row_numbers_or_unverified_candidates() {
        let mut state = visible();
        let first = Peer {
            mac: "first".into(),
            name: Some("iPhone".into()),
            rssi: None,
            last_seen: None,
            fresh: true,
            connection: None,
        };
        state.peers = vec![
            first.clone(),
            Peer {
                mac: "second".into(),
                name: None,
                ..first
            },
        ];
        let panel = Panel {
            snapshot: &state,
            open: true,
            incoming: false,
            page: 0,
        };
        assert_eq!(
            panel.hit(720, 620.0, 132.0),
            Some(Action::Perform(Command::Send("first".into())))
        );
        assert_eq!(panel.hit(720, 620.0, 167.0), None);
    }

    #[test]
    fn progress_is_measured_and_not_marked_done_until_verified() {
        let mut state = Snapshot {
            outbound: Some(Outbound {
                phase: "sending".into(),
                ..Outbound::default()
            }),
            ..visible()
        };
        assert_eq!(progress(&state), None);
        let tx = state.outbound.as_mut().unwrap();
        tx.sent_bytes = Some(50);
        tx.total_bytes = Some(50);
        assert_eq!(progress(&state), Some(0.99));
        state.outbound.as_mut().unwrap().phase = "complete".into();
        assert_eq!(progress(&state), Some(1.0));
    }

    #[test]
    fn wifi_block_and_incomplete_consent_details_fail_closed() {
        let mut state = Snapshot {
            control: true,
            status: Some(Status {
                installed: true,
                start_blocked: true,
                ..Status::default()
            }),
            ..Snapshot::default()
        };
        assert!(!state.allows(&Command::Power(true)));
        assert!(!state.allows(&Command::Find(true)));
        state.status = visible().status;
        state.incoming = Some(Incoming {
            id: "current".into(),
            sender: "iPhone".into(),
            detail: "photo.jpg".into(),
        });
        let accept = Command::Consent {
            id: "current".into(),
            accept: true,
        };
        assert!(state.allows(&accept));
        assert!(!state.allows(&Command::Consent {
            id: "stale".into(),
            accept: true
        }));
        state.incoming.as_mut().unwrap().detail = "o".repeat(50);
        assert!(!state.allows(&accept));
        assert!(state.allows(&Command::Consent {
            id: "current".into(),
            accept: false
        }));
        state.command = Some(Command::Send("current".into()));
        assert!(state.allows(&Command::Power(false)));
    }
}

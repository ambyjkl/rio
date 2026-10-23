//! Notifications through the `org.freedesktop.Notifications` D-Bus service.
//!
//! A notification without a click callback is a single blocking call. One with
//! a callback goes to one persistent worker with one shared signal
//! subscription; notifications never retain individual threads, connections,
//! or D-Bus subscriptions.

use crate::notification::{activate, Activation, Notification};
use futures::{channel::mpsc, FutureExt, StreamExt};
use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use zbus::{Connection, Proxy};

const MAX_PENDING: usize = 64;
const MAX_ACTIVE: usize = 64;
const MAX_EARLY_SIGNALS: usize = 256;
const DESTINATION: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";

#[derive(Default)]
struct Request {
    title: String,
    body: String,
    app_name: String,
    icon: String,
    on_activate: Option<Activation>,
}

pub(crate) fn show(notification: &Notification, on_activate: Option<Activation>) {
    match on_activate {
        None => show_blocking(notification),
        Some(callback) => send_to_worker(Request {
            title: notification.title.clone(),
            body: notification.body.clone(),
            app_name: notification.app_name.clone().unwrap_or_default(),
            icon: notification.icon.clone().unwrap_or_default(),
            on_activate: Some(callback),
        }),
    }
}

fn send_to_worker(request: Request) {
    static WORKER: OnceLock<Mutex<mpsc::Sender<Request>>> = OnceLock::new();
    let sender = WORKER.get_or_init(|| {
        let (sender, receiver) = mpsc::channel(MAX_PENDING);
        std::thread::Builder::new()
            .name("rio-notifications".into())
            .spawn(move || {
                // zbus uses Tokio when any workspace consumer (e.g. ashpd)
                // enables it. Its I/O and timeouts need a live runtime here.
                if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    runtime.block_on(worker(receiver));
                }
            })
            .ok();
        Mutex::new(sender)
    });
    if let Ok(mut sender) = sender.lock() {
        let _ = sender.try_send(request);
    }
}

async fn worker(mut requests: mpsc::Receiver<Request>) {
    while let Some(request) = requests.next().await {
        let Ok(builder) = zbus::connection::Builder::session() else {
            continue;
        };
        let Ok(connection) = builder.method_timeout(Duration::from_secs(5)).build().await
        else {
            continue;
        };
        let Ok(mut session) = Session::new(connection).await else {
            continue;
        };
        if session.send_request(request).await.is_err() {
            continue;
        }
        loop {
            futures::select! {
                request = requests.next().fuse() => {
                    let Some(request) = request else { return };
                    if session.send_request(request).await.is_err() {
                        break;
                    }
                },
                event = session.next_event().fuse() => match event {
                    Event::Signal(owner, signal) => session.handle(owner, signal, None),
                    Event::OwnerLost(owner) => session.forget_owner(&owner),
                    Event::OwnerAcquired => (),
                    Event::Disconnected => break,
                },
            }
        }
    }
}

struct Pending {
    callback: Activation,
    token: Option<String>,
    /// Order of arrival, to find the oldest one.
    sequence: u64,
}

struct Session {
    connection: Connection,
    signals: zbus::proxy::SignalStream<'static>,
    owners: zbus::fdo::NameOwnerChangedStream,
    active: HashMap<(String, u32), Pending>,
    next_sequence: u64,
}

enum Event {
    Signal(String, NotificationEvent),
    OwnerLost(String),
    OwnerAcquired,
    Disconnected,
}

enum NotificationEvent {
    Token(u32, String),
    Action(u32, String),
    Closed(u32),
}

impl Session {
    async fn new(connection: Connection) -> zbus::Result<Self> {
        let proxy = Proxy::new(&connection, DESTINATION, PATH, DESTINATION).await?;
        // Subscribe before any Notify, including all three notification signals.
        let signals = proxy.receive_all_signals().await?;
        let owners = zbus::fdo::DBusProxy::new(&connection)
            .await?
            .receive_name_owner_changed_with_args(&[(0, DESTINATION)])
            .await?;
        Ok(Self {
            connection,
            signals,
            owners,
            active: HashMap::new(),
            next_sequence: 0,
        })
    }

    async fn next_event(&mut self) -> Event {
        loop {
            futures::select! {
                message = self.signals.next().fuse() => {
                    let Some(message) = message else { return Event::Disconnected };
                    let event = match message.header().member().map(|m| m.as_str()) {
                        Some("ActivationToken") => message.body().deserialize::<(u32, String)>()
                            .ok().map(|(id, token)| NotificationEvent::Token(id, token)),
                        Some("ActionInvoked") => message.body().deserialize::<(u32, String)>()
                            .ok().map(|(id, action)| NotificationEvent::Action(id, action)),
                        Some("NotificationClosed") => message.body().deserialize::<(u32, u32)>()
                            .ok().map(|(id, _)| NotificationEvent::Closed(id)),
                        _ => None,
                    };
                    if let (Some(event), Some(owner)) = (event, message.header().sender()) {
                        return Event::Signal(owner.to_string(), event);
                    }
                },
                change = self.owners.next().fuse() => {
                    let Some(change) = change else { return Event::Disconnected };
                    let Ok(args) = change.args() else { continue };
                    // Initial acquisition may be the service auto-started by
                    // Notify. Losing/replacing an owner invalidates all IDs.
                    return if let Some(owner) = args.old_owner().as_ref() {
                        Event::OwnerLost(owner.to_string())
                    } else {
                        Event::OwnerAcquired
                    };
                },
            }
        }
    }

    /// Keep `callback` until its notification is clicked or closed.
    ///
    /// Servers may never close a notification with actions: Plasma keeps it
    /// usable in the history after the popup is gone. To bound the callbacks,
    /// the oldest notification loses its own; new ones must still be shown.
    fn retain(&mut self, key: (String, u32), callback: Activation) {
        if self.active.len() >= MAX_ACTIVE {
            let oldest = self
                .active
                .iter()
                .min_by_key(|(_, pending)| pending.sequence)
                .map(|(key, _)| key.clone());
            if let Some(oldest) = oldest {
                self.active.remove(&oldest);
            }
        }
        let sequence = self.next_sequence;
        self.next_sequence += 1;
        self.active.insert(
            key,
            Pending {
                callback,
                token: None,
                sequence,
            },
        );
    }

    fn forget_owner(&mut self, owner: &str) {
        self.active.retain(|(sender, _), _| sender != owner);
    }

    fn handle(
        &mut self,
        owner: String,
        event: NotificationEvent,
        early: Option<&mut VecDeque<(String, NotificationEvent)>>,
    ) {
        let id = match &event {
            NotificationEvent::Token(id, _)
            | NotificationEvent::Action(id, _)
            | NotificationEvent::Closed(id) => *id,
        };
        // IDs are scoped to a server's unique bus name. A restarted server
        // must never activate a callback belonging to its predecessor.
        let key = (owner, id);
        if !self.active.contains_key(&key) {
            // The server may emit a token/action before returning the ID from
            // Notify. Retain a bounded ordered buffer only while a call is in flight.
            if let Some(early) = early {
                if early.len() == MAX_EARLY_SIGNALS {
                    early.pop_front();
                }
                early.push_back((key.0, event));
            }
            return;
        }
        match event {
            NotificationEvent::Token(_, token) => {
                self.active.get_mut(&key).unwrap().token = Some(token)
            }
            NotificationEvent::Action(_, action) if action == "default" => {
                let pending = self.active.remove(&key).unwrap();
                activate(pending.callback, pending.token);
            }
            NotificationEvent::Closed(_) => {
                self.active.remove(&key);
            }
            _ => (),
        }
    }

    async fn send_request(&mut self, request: Request) -> zbus::Result<()> {
        let connection = self.connection.clone();
        let proxy = Proxy::new(&connection, DESTINATION, PATH, DESTINATION).await?;
        let hints: HashMap<&str, zbus::zvariant::Value<'_>> = HashMap::new();
        let body_markup = match proxy.call_method("GetCapabilities", &()).await {
            Ok(reply) => reply
                .body()
                .deserialize::<Vec<String>>()
                .map(|names| names.iter().any(|name| name == "body-markup"))
                .unwrap_or(false),
            Err(_) => false,
        };
        let body = if body_markup {
            escape_markup(&request.body)
        } else {
            Cow::Borrowed(request.body.as_str())
        };
        let actions: &[&str] = if request.on_activate.is_some() {
            &["default", "Show terminal"]
        } else {
            &[]
        };
        let reply = async {
            let response = proxy
                .call_method(
                    "Notify",
                    &(
                        request.app_name.as_str(),
                        0u32,
                        request.icon.as_str(),
                        request.title.as_str(),
                        body.as_ref(),
                        actions,
                        &hints,
                        -1i32,
                    ),
                )
                .await?;
            let id: u32 = response.body().deserialize()?;
            let owner = response
                .header()
                .sender()
                .map(|name| name.to_string())
                .ok_or_else(|| {
                    zbus::Error::Failure("Notify reply has no sender".into())
                })?;
            zbus::Result::Ok((owner, id))
        };
        futures::pin_mut!(reply);
        let mut early = VecDeque::new();
        let key = loop {
            // Continuously drain signals while awaiting the reply. Otherwise a
            // full signal queue can block the connection reader and the reply!
            futures::select! {
                result = reply.as_mut().fuse() => match result {
                    Ok(key) => break key,
                    // A failed delivery must not discard callbacks for other
                    // still-visible notifications on the same connection.
                    Err(_) if !connection.is_closed() => return Ok(()),
                    Err(error) => return Err(error),
                },
                event = self.next_event().fuse() => match event {
                    Event::Signal(owner, event) => self.handle(owner, event, request.on_activate.as_ref().map(|_| &mut early)),
                    Event::OwnerAcquired => (),
                    Event::OwnerLost(owner) => {
                        self.forget_owner(&owner);
                        return Ok(());
                    }
                    Event::Disconnected => return Err(zbus::Error::Failure("notification bus disconnected".into())),
                },
            }
        };
        if let Some(callback) = request.on_activate {
            self.retain(key, callback);
            for (owner, event) in early {
                self.handle(owner, event, None);
            }
        }
        Ok(())
    }
}


fn show_blocking(notification: &Notification) {
    let Ok(connection) = zbus::blocking::Connection::session() else {
        return;
    };
    let Ok(proxy) = zbus::blocking::Proxy::new(
        &connection,
        "org.freedesktop.Notifications",
        "/org/freedesktop/Notifications",
        "org.freedesktop.Notifications",
    ) else {
        return;
    };
    // A server with the `body-markup` capability reads the body as markup
    // (`<b>`, `<a href>`, `<img>`), and the body can come from terminal
    // output, so it is escaped there. A server without it shows the body as
    // it is, where an escaped `&amp;` would be printed literally. The summary
    // is plain text for every server.
    let capabilities: Result<Vec<String>, _> = proxy.call("GetCapabilities", &());
    let body_markup = capabilities
        .map(|capabilities| capabilities.iter().any(|name| name == "body-markup"))
        .unwrap_or(false);
    let body = if body_markup {
        escape_markup(&notification.body)
    } else {
        Cow::Borrowed(notification.body.as_str())
    };
    let hints: HashMap<&str, zbus::zvariant::Value<'_>> = HashMap::new();
    let _: Result<u32, _> = proxy.call(
        "Notify",
        &(
            notification.app_name.as_deref().unwrap_or(""), // app_name
            0u32,                                           // replaces_id
            notification.icon.as_deref().unwrap_or(""),     // app_icon
            notification.title.as_str(),                    // summary
            body.as_ref(),                                  // body
            &[] as &[&str],                                 // actions
            &hints,                                         // hints
            -1i32,                                          // expire_timeout
        ),
    );
}

/// Escape `text` so a server that reads the body as markup shows it as
/// written and cannot be handed a tag.
fn escape_markup(text: &str) -> Cow<'_, str> {
    if !text.contains(['&', '<', '>']) {
        return Cow::Borrowed(text);
    }
    let mut escaped = String::with_capacity(text.len() + 8);
    for c in text.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            c => escaped.push(c),
        }
    }
    Cow::Owned(escaped)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_is_borrowed() {
        assert!(matches!(escape_markup("build finished"), Cow::Borrowed(_)));
    }

    #[test]
    fn escapes_markup() {
        assert_eq!(
            escape_markup(r#"<a href="http://x">a && b</a>"#),
            r#"&lt;a href="http://x"&gt;a &amp;&amp; b&lt;/a&gt;"#
        );
    }

    #[test]
    fn an_entity_is_not_read_as_one() {
        assert_eq!(escape_markup("&lt;b&gt;"), "&amp;lt;b&amp;gt;");
    }
}

#[cfg(test)]
#[path = "notification_tests.rs"]
mod activation_tests;

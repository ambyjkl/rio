//! Toast notifications through WinRT.

use crate::notification::{activate, Activation, Notification};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use windows::core::{IInspectable, HSTRING};
use windows::Data::Xml::Dom::XmlDocument;
use windows::Foundation::TypedEventHandler;
use windows::UI::Notifications::{
    ToastDismissalReason, ToastDismissedEventArgs, ToastFailedEventArgs,
    ToastNotification, ToastNotificationManager,
};

const MAX_PENDING: usize = 64;

// Keeps the native toast alive for its in-process activation events, without
// reference cycles through the handlers.
struct Pending {
    _toast: ToastNotification,
    callback: Activation,
}

fn pending() -> &'static Mutex<BTreeMap<u64, Pending>> {
    static PENDING: OnceLock<Mutex<BTreeMap<u64, Pending>>> = OnceLock::new();
    PENDING.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn finish(id: u64, activated: bool) {
    let entry = pending()
        .lock()
        .ok()
        .and_then(|mut entries| entries.remove(&id));
    if let Some(entry) = entry {
        if activated {
            activate(entry.callback, None);
        }
    }
}

pub(crate) fn show(notification: &Notification, on_activate: Option<Activation>) {
    let Ok(xml) = XmlDocument::new() else {
        return;
    };
    if xml
        .LoadXml(&HSTRING::from(toast_xml(
            &notification.title,
            &notification.body,
        )))
        .is_err()
    {
        return;
    }
    let Ok(toast) = ToastNotification::CreateToastNotification(&xml) else {
        return;
    };
    let notifier = match notification.app_name.as_deref() {
        Some(app_name) => {
            ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(app_name))
        }
        None => ToastNotificationManager::CreateToastNotifier(),
    };
    let Ok(notifier) = notifier else {
        return;
    };
    let Some(callback) = on_activate else {
        let _ = notifier.Show(&toast);
        return;
    };
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let registered = toast
        .Activated(&TypedEventHandler::<ToastNotification, IInspectable>::new(
            move |_, _| {
                finish(id, true);
                Ok(())
            },
        ))
        .and_then(|_| {
            toast.Dismissed(&TypedEventHandler::<
                ToastNotification,
                ToastDismissedEventArgs,
            >::new(move |_, args| {
                // A timed-out banner can still be clicked in Action Center.
                let reason = args.as_ref().and_then(|args| args.Reason().ok());
                if reason != Some(ToastDismissalReason::TimedOut) {
                    finish(id, false);
                }
                Ok(())
            }))
        })
        .and_then(|_| {
            toast.Failed(
                &TypedEventHandler::<ToastNotification, ToastFailedEventArgs>::new(
                    move |_, _| {
                        finish(id, false);
                        Ok(())
                    },
                ),
            )
        });
    if registered.is_err() {
        let _ = notifier.Show(&toast);
        return;
    }
    if let Ok(mut entries) = pending().lock() {
        // Notification history may outlive its in-process events. Bound the
        // retained callbacks even if Windows never reports dismissal.
        if entries.len() >= MAX_PENDING {
            entries.pop_first();
        }
        entries.insert(
            id,
            Pending {
                _toast: toast.clone(),
                callback,
            },
        );
    }
    if notifier.Show(&toast).is_err() {
        finish(id, false);
    }
}

fn toast_xml(title: &str, body: &str) -> String {
    format!(
        r#"<toast><visual><binding template="ToastGeneric"><text>{}</text><text>{}</text></binding></visual></toast>"#,
        escape_xml(title),
        escape_xml(body),
    )
}

/// Escape `text` for use as XML character data.
///
/// The title and body can come from terminal output, so they must not be able
/// to add elements to the toast. Control characters XML 1.0 forbids are
/// dropped, since one of them would make the whole document fail to load.
fn escape_xml(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            '\t' | '\n' | '\r' => escaped.push(c),
            c if c < ' ' || c == '\u{FFFE}' || c == '\u{FFFF}' => {}
            c => escaped.push(c),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_markup() {
        assert_eq!(
            escape_xml(r#"<a href="x">&'</a>"#),
            "&lt;a href=&quot;x&quot;&gt;&amp;&apos;&lt;/a&gt;"
        );
    }

    #[test]
    fn drops_forbidden_control_characters() {
        assert_eq!(escape_xml("a\x1b[0m\0b\tc\n"), "a[0mb\tc\n");
    }

    #[test]
    fn text_cannot_add_toast_elements() {
        let xml = toast_xml("</text><actions/>", "body");
        assert!(!xml.contains("<actions/>"));
        assert_eq!(xml.matches("<text>").count(), 2);
    }
}

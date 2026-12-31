//! Raising a Windows notification for a message.
//!
//! The rest of the program talks to the `Notifier` trait, so the streaming code can be tested without a screen.

use crate::protocol::Note;
use std::sync::Arc;
use tauri_winrt_notification::{Duration as ToastDuration, Scenario, Sound, Toast};

/// The name Windows files our notifications under (Settings > System > Notifications).
pub const APP_ID: &str = "GazmanDevelopment.NtfyTray";
pub const APP_NAME: &str = "ntfy-tray";

pub trait Notifier: Send + Sync {
    fn notify(&self, note: &Note);
    /// "N more messages", after a burst that was folded into one.
    fn summary(&self, count: usize);
}

/// What a message's priority means for how loudly it is announced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Urgency {
    pub silent: bool,
    pub long: bool,
    /// Stays on screen until dismissed.
    pub sticky: bool,
}

pub fn urgency(priority: u8) -> Urgency {
    match priority {
        0..=2 => Urgency { silent: true, long: false, sticky: false },
        3 => Urgency { silent: false, long: false, sticky: false },
        4 => Urgency { silent: false, long: true, sticky: false },
        _ => Urgency { silent: false, long: true, sticky: true },
    }
}

pub struct WinNotifier {
    open_window: Arc<dyn Fn() + Send + Sync>,
}

impl WinNotifier {
    pub fn new(open_window: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self { open_window }
    }

    fn show(&self, toast: Toast) {
        if let Err(e) = toast.show() {
            tracing::warn!("could not show a notification: {e}");
        }
    }
}

impl Notifier for WinNotifier {
    fn notify(&self, note: &Note) {
        let u = urgency(note.priority);
        let mut toast = Toast::new(APP_ID)
            .title(note.heading())
            .text1(&truncate(&note.message, 300))
            .text2(&format!("{} · {}", note.server_name, note.topic))
            .duration(if u.long { ToastDuration::Long } else { ToastDuration::Short })
            .sound(if u.silent {
                None
            } else if note.priority >= 4 {
                Some(Sound::Reminder)
            } else {
                Some(Sound::Default)
            });
        if u.sticky {
            toast = toast.scenario(Scenario::Reminder);
        }
        // Only addresses that passed `protocol::safe_web_url` ever get here.
        let click = note.click.clone();
        let buttons: Vec<String> = note.actions.iter().map(|a| a.url.clone()).collect();
        for (i, a) in note.actions.iter().enumerate() {
            toast = toast.add_button(&a.label, &format!("view:{i}"));
        }
        let open_window = self.open_window.clone();
        toast = toast.launch("body").on_activated(move |arg| {
            match arg.as_deref() {
                Some(a) if a.starts_with("view:") => {
                    if let Some(url) = a[5..].parse::<usize>().ok().and_then(|i| buttons.get(i)) {
                        open_url(url);
                    }
                }
                _ => match &click {
                    Some(url) => open_url(url),
                    None => open_window(),
                },
            }
            Ok(())
        });
        self.show(toast);
    }

    fn summary(&self, count: usize) {
        let open_window = self.open_window.clone();
        let toast = Toast::new(APP_ID)
            .title("ntfy-tray")
            .text1(&format!("{count} more messages arrived"))
            .text2("Click to see them all")
            .launch("body")
            .on_activated(move |_| {
                open_window();
                Ok(())
            });
        self.show(toast);
    }
}

pub fn open_url(url: &str) {
    // Belt and braces: the cleaning step already guarantees this.
    if crate::protocol::safe_web_url(url).is_some()
        && let Err(e) = open::that(url)
    {
        tracing::warn!("could not open a link: {e}");
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max { s.to_string() } else { s.chars().take(max).collect::<String>() + "…" }
}

/// Without this entry Windows may not show notifications from a program that was not installed with an installer,
/// and would label them with the wrong name. It is per user .
pub fn register_app_id(icon: Option<&std::path::Path>) -> anyhow::Result<()> {
    use winreg::{RegKey, enums::HKEY_CURRENT_USER};
    let key = RegKey::predef(HKEY_CURRENT_USER).create_subkey(format!(r"Software\Classes\AppUserModelId\{APP_ID}"))?.0;
    key.set_value("DisplayName", &APP_NAME)?;
    if let Some(icon) = icon {
        key.set_value("IconUri", &icon.display().to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn priority_decides_how_loud_a_notification_is() {
        assert!(urgency(1).silent && urgency(2).silent);
        assert!(!urgency(3).silent && !urgency(3).long && !urgency(3).sticky);
        assert!(urgency(4).long && !urgency(4).sticky);
        assert!(urgency(5).long && urgency(5).sticky);
    }

    #[test]
    fn long_text_is_cut_for_the_toast() {
        assert_eq!(truncate("short", 10), "short");
        assert_eq!(truncate("abcdefghij", 4), "abcd…");
    }
}

//! The window (messages, servers and topics, settings) and the tray icon that brings it back.
//!
//! The window is only ever hidden, not closed: closing it leaves the program running in the tray.
//! Everything here runs on the main thread. The network tasks send `CoreEvent`s over a channel and wake the window.

use crate::config::{AppDirs, AuthKind, Config, Server, Topic, normalise_url, validate_topic};
use crate::core::Core;
use crate::history::History;
use crate::icon::{self, IconState};
use crate::notify::open_url;
use crate::protocol::Note;
use crate::secrets::SecretStore;
use crate::state::StateStore;
use crate::stream::{ConnStatus, CoreEvent};
use chrono::{DateTime, Local};
use eframe::egui::{self, Color32, RichText};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};
use tray_icon::menu::{CheckMenuItem, MenuEvent, MenuId};
use tray_icon::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

const MAX_SHOWN: usize = 300;
const HISTORY_SAVE_EVERY: Duration = Duration::from_secs(3);

/// What the tray icon and its menu ask the window to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCmd {
    Show,
    TogglePause,
    Quit,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Messages,
    Servers,
    Settings,
}

enum Action {
    RemoveServer(usize),
    Check(usize),
    SendTest(usize, String),
}

pub struct Tray {
    pub icon: TrayIcon,
    pub pause_item: CheckMenuItem,
    pub open_id: MenuId,
    pub pause_id: MenuId,
    pub quit_id: MenuId,
}

/// Routes menu and icon clicks into `TrayCmd`s. Called once, after the tray icon exists.
pub fn wire_tray_events(tray: &Tray, tx: std::sync::mpsc::Sender<TrayCmd>, ctx: egui::Context) {
    let (open, pause, quit) = (tray.open_id.clone(), tray.pause_id.clone(), tray.quit_id.clone());
    let tx_menu = tx.clone();
    let ctx_menu = ctx.clone();
    MenuEvent::set_event_handler(Some(Arc::new(move |e: MenuEvent| {
        let cmd = if e.id == open {
            TrayCmd::Show
        } else if e.id == pause {
            TrayCmd::TogglePause
        } else if e.id == quit {
            TrayCmd::Quit
        } else {
            return;
        };
        let _ = tx_menu.send(cmd);
        ctx_menu.request_repaint();
    })));
    TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
        if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e {
            let _ = tx.send(TrayCmd::Show);
            ctx.request_repaint();
        }
    }));
}

pub fn build_tray(paused: bool) -> anyhow::Result<Tray> {
    use tray_icon::menu::{Menu, MenuItem, PredefinedMenuItem};
    let open = MenuItem::new("Open ntfy-tray", true, None);
    let pause = CheckMenuItem::new("Pause notifications", true, paused, None);
    let quit = MenuItem::new("Quit", true, None);
    let menu = Menu::new();
    menu.append_items(&[&open, &pause, &PredefinedMenuItem::separator(), &quit])?;
    let icon = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip("ntfy-tray")
        .with_icon(icon::tray_icon(if paused { IconState::Paused } else { IconState::Normal })?)
        .build()?;
    Ok(Tray { open_id: open.id().clone(), pause_id: pause.id().clone(), quit_id: quit.id().clone(), icon, pause_item: pause })
}

pub struct NtfyApp {
    dirs: AppDirs,
    cfg: Config,
    draft: Config,
    core: Core,
    secrets: Arc<dyn SecretStore>,
    state: Arc<StateStore>,
    history: History,
    events: Receiver<CoreEvent>,
    tray_cmds: Receiver<TrayCmd>,
    tray: Option<Tray>,
    paused: Arc<AtomicBool>,

    tab: Tab,
    quitting: bool,
    startup_notice: Option<String>,
    problems: Vec<String>,
    status: HashMap<String, ConnStatus>,
    typed: HashMap<String, String>,
    has_secret: HashMap<String, bool>,
    new_topic: HashMap<String, String>,
    topic_error: HashMap<String, String>,
    test_result: HashMap<String, (bool, String)>,
    topic_filter: Option<String>,
    confirm_clear: bool,
    last_icon: Option<(IconState, String)>,
    last_save: Instant,
    startup_on: bool,
    startup_error: Option<String>,
    /// eframe shows the window after its first frame whatever was asked, so for a hidden start we keep telling it to hide for a moment.
    hide_until: Option<Instant>,
}

pub struct AppParts {
    pub dirs: AppDirs,
    pub cfg: Config,
    pub core: Core,
    pub secrets: Arc<dyn SecretStore>,
    pub state: Arc<StateStore>,
    pub events: Receiver<CoreEvent>,
    pub tray_cmds: Receiver<TrayCmd>,
    pub tray: Option<Tray>,
    pub paused: Arc<AtomicBool>,
    pub startup_notice: Option<String>,
    pub start_hidden: bool,
    /// Which tab to open on. `None` means the messages, or the servers when none are set up yet.
    pub tab: Option<Tab>,
}

impl NtfyApp {
    pub fn new(p: AppParts) -> Self {
        let history = if p.cfg.general.keep_history {
            History::load(&p.dirs.history_file, p.cfg.general.history_limit)
        } else {
            History::new(p.cfg.general.history_limit)
        };
        let has_secret = p.cfg.servers.iter().map(|s| (s.id.clone(), p.secrets.get(&s.id).ok().flatten().is_some())).collect();
        let tab = p.tab.unwrap_or(if p.cfg.servers.is_empty() { Tab::Servers } else { Tab::Messages });
        let mut app = Self {
            draft: p.cfg.clone(),
            cfg: p.cfg,
            dirs: p.dirs,
            core: p.core,
            secrets: p.secrets,
            state: p.state,
            history,
            events: p.events,
            tray_cmds: p.tray_cmds,
            tray: p.tray,
            paused: p.paused,
            tab,
            quitting: false,
            startup_notice: p.startup_notice,
            problems: Vec::new(),
            status: HashMap::new(),
            typed: HashMap::new(),
            has_secret,
            new_topic: HashMap::new(),
            topic_error: HashMap::new(),
            test_result: HashMap::new(),
            topic_filter: None,
            confirm_clear: false,
            last_icon: None,
            last_save: Instant::now(),
            startup_on: crate::autostart::Autostart::new().is_enabled(),
            startup_error: None,
            hide_until: p.start_hidden.then(|| Instant::now() + Duration::from_secs(3)),
        };
        app.core.apply(&app.cfg);
        app
    }

    // ------------------------------------------------------------------ housekeeping

    fn show_window(&mut self, ctx: &egui::Context) {
        self.hide_until = None;
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    }

    fn quit(&mut self) -> ! {
        self.quitting = true;
        self.core.stop();
        self.save_history(true);
        // Dropping the tray icon removes it from the notification area at once.
        self.tray = None;
        std::process::exit(0);
    }

    fn save_history(&mut self, force: bool) {
        if !self.cfg.general.keep_history || !(force || self.history.is_dirty()) {
            return;
        }
        if let Err(e) = self.history.save(&self.dirs.history_file) {
            tracing::warn!("could not save the history: {e:#}");
        }
        self.last_save = Instant::now();
    }

    fn set_paused(&mut self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
        self.cfg.general.paused = paused;
        self.draft.general.paused = paused;
        if let Some(t) = &self.tray {
            t.pause_item.set_checked(paused);
        }
        self.save_general();
    }

    fn save_general(&mut self) {
        self.cfg.general = self.draft.general.clone();
        self.history.set_limit(self.cfg.general.history_limit);
        if let Err(e) = self.cfg.save(&self.dirs.config_file) {
            self.problems = vec![format!("Could not save the settings: {e:#}")];
        }
    }

    fn drain_tray(&mut self, ctx: &egui::Context) {
        while let Ok(cmd) = self.tray_cmds.try_recv() {
            match cmd {
                TrayCmd::Show => self.show_window(ctx),
                TrayCmd::TogglePause => {
                    let now = self.tray.as_ref().map(|t| t.pause_item.is_checked()).unwrap_or(!self.paused.load(Ordering::Relaxed));
                    self.set_paused(now);
                }
                TrayCmd::Quit => self.quit(),
            }
        }
    }

    fn drain_events(&mut self) {
        while let Ok(ev) = self.events.try_recv() {
            match ev {
                CoreEvent::Status { server_id, status } => {
                    self.status.insert(server_id, status);
                }
                CoreEvent::Note(note) => {
                    self.history.push(*note);
                }
                CoreEvent::TestResult { server_id, ok, text } => {
                    self.test_result.insert(server_id, (ok, text));
                }
            }
        }
    }

    fn icon_state(&self) -> IconState {
        if self.paused.load(Ordering::Relaxed) {
            return IconState::Paused;
        }
        let known: HashSet<&str> = self.cfg.servers.iter().map(|s| s.id.as_str()).collect();
        let problem = self.status.iter().any(|(id, s)| {
            known.contains(id.as_str())
                && matches!(s, ConnStatus::Retrying { .. } | ConnStatus::AuthRefused { .. } | ConnStatus::Invalid { .. })
        });
        if problem {
            IconState::Problem
        } else if self.history.unread() > 0 {
            IconState::Unread
        } else {
            IconState::Normal
        }
    }

    fn tooltip(&self) -> String {
        let active: Vec<&Server> = self.cfg.servers.iter().filter(|s| s.enabled && !s.active_topics().is_empty()).collect();
        let connected = active.iter().filter(|s| matches!(self.status.get(&s.id), Some(ConnStatus::Connected))).count();
        let mut t = format!("ntfy-tray\n{connected} of {} servers connected", active.len());
        if self.history.unread() > 0 {
            t.push_str(&format!("\n{} unread", self.history.unread()));
        }
        if self.paused.load(Ordering::Relaxed) {
            t.push_str("\nNotifications paused");
        }
        t
    }

    fn refresh_tray(&mut self) {
        let key = (self.icon_state(), self.tooltip());
        if self.last_icon.as_ref() == Some(&key) {
            return;
        }
        if let Some(t) = &self.tray {
            if let Ok(i) = icon::tray_icon(key.0) {
                let _ = t.icon.set_icon(Some(i));
            }
            let _ = t.icon.set_tooltip(Some(&key.1));
        }
        self.last_icon = Some(key);
    }

    // ------------------------------------------------------------------ applying settings

    fn dirty(&self) -> bool {
        self.draft.servers != self.cfg.servers || self.typed.values().any(|v| !v.is_empty())
    }

    fn revert(&mut self) {
        self.draft.servers = self.cfg.servers.clone();
        self.typed.clear();
        self.problems.clear();
        self.new_topic.clear();
        self.topic_error.clear();
    }

    fn apply(&mut self) {
        let mut d = self.draft.clone();
        for s in &mut d.servers {
            s.name = s.name.trim().to_string();
            s.username = s.username.trim().to_string();
            if let Ok(u) = normalise_url(&s.url) {
                s.url = u;
            }
        }
        let problems = d.problems();
        if !problems.is_empty() {
            self.problems = problems;
            return;
        }
        // Save the settings first: if that fails nothing else has changed, so nothing has to be put back.
        if let Err(e) = d.save(&self.dirs.config_file) {
            self.problems = vec![format!("Could not save the settings: {e:#}")];
            return;
        }
        let mut failures = Vec::new();
        for s in &d.servers {
            let result = match (s.auth, self.typed.get(&s.id).filter(|v| !v.is_empty())) {
                (AuthKind::None, _) => self.secrets.delete(&s.id).map(|_| false),
                (_, Some(secret)) => self.secrets.set(&s.id, secret).map(|_| true),
                (_, None) => Ok(self.has_secret.get(&s.id).copied().unwrap_or(false)),
            };
            match result {
                Ok(has) => {
                    self.has_secret.insert(s.id.clone(), has);
                }
                Err(e) => failures
                    .push(format!("{}: could not update the saved sign-in ({e:#}). Type it again and press Apply.", s.display_name())),
            }
        }
        for old in &self.cfg.servers {
            if !d.servers.iter().any(|s| s.id == old.id) {
                let _ = self.secrets.delete(&old.id);
                self.state.forget(&old.id);
                self.status.remove(&old.id);
            }
        }
        self.cfg = d.clone();
        self.draft = d;
        if failures.is_empty() {
            self.typed.clear();
        }
        self.problems = failures;
        self.core.apply(&self.cfg);
    }

    // ------------------------------------------------------------------ drawing

    fn banner(&mut self, ui: &mut egui::Ui) {
        if let Some(n) = self.startup_notice.clone() {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(Color32::from_rgb(180, 83, 9), n);
                if ui.small_button("Dismiss").clicked() {
                    self.startup_notice = None;
                }
            });
            ui.separator();
        }
    }

    fn messages_tab(&mut self, ui: &mut egui::Ui) {
        self.history.mark_read();
        ui.horizontal(|ui| {
            let topics = self.history.topics();
            egui::ComboBox::from_id_salt("topic_filter")
                .selected_text(self.topic_filter.clone().unwrap_or_else(|| "All topics".into()))
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.topic_filter, None, "All topics");
                    for t in topics {
                        ui.selectable_value(&mut self.topic_filter, Some(t.clone()), t);
                    }
                });
            ui.label(RichText::new(format!("{} messages", self.history.len())).weak());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.confirm_clear {
                    if ui.button("Yes, clear them").clicked() {
                        self.history.clear();
                        self.confirm_clear = false;
                    }
                    if ui.button("Cancel").clicked() {
                        self.confirm_clear = false;
                    }
                } else if ui.button("Clear history").clicked() {
                    self.confirm_clear = true;
                }
            });
        });
        ui.separator();
        if self.history.is_empty() {
            ui.add_space(24.0);
            ui.vertical_centered(|ui| {
                ui.label(RichText::new("No messages yet").heading());
                ui.label("New messages from your topics will appear here.");
                if self.cfg.servers.is_empty() {
                    ui.label("Start by adding a server on the Servers tab.");
                }
            });
            return;
        }
        let filter = self.topic_filter.clone();
        let shown: Vec<&Note> =
            self.history.newest_first().filter(|n| filter.as_deref().is_none_or(|f| n.topic == f)).take(MAX_SHOWN).collect();
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            for note in shown {
                note_card(ui, note);
            }
            if self.history.len() > MAX_SHOWN {
                ui.label(RichText::new(format!("Showing the newest {MAX_SHOWN}.")).weak());
            }
        });
    }

    fn servers_tab(&mut self, ui: &mut egui::Ui) {
        let mut actions: Vec<Action> = Vec::new();
        let Self { draft, typed, has_secret, status, new_topic, topic_error, test_result, .. } = self;

        egui::ScrollArea::vertical().auto_shrink([false, false]).max_height(ui.available_height() - 70.0).show(ui, |ui| {
            if draft.servers.is_empty() {
                ui.add_space(16.0);
                ui.label("No servers yet. Add the ntfy server you use (ntfy.sh, or your own), then the topics to follow on it.");
            }
            for (i, server) in draft.servers.iter_mut().enumerate() {
                let id = server.id.clone();
                let (colour, text) = status_line(server, status.get(&id));
                let title = RichText::new(server.display_name()).color(colour).strong();
                egui::CollapsingHeader::new(title).id_salt(&id).default_open(true).show(ui, |ui| {
                    ui.label(RichText::new(text).color(colour));
                    egui::Grid::new(format!("grid-{id}")).num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                        ui.label("Name");
                        ui.text_edit_singleline(&mut server.name);
                        ui.end_row();

                        ui.label("Address");
                        ui.add(egui::TextEdit::singleline(&mut server.url).hint_text("https://ntfy.sh").desired_width(280.0));
                        ui.end_row();

                        ui.label("Sign-in");
                        egui::ComboBox::from_id_salt(format!("auth-{id}"))
                            .selected_text(match server.auth {
                                AuthKind::None => "None (anonymous)",
                                AuthKind::Token => "Access token",
                                AuthKind::Basic => "Username and password",
                            })
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut server.auth, AuthKind::None, "None (anonymous)");
                                ui.selectable_value(&mut server.auth, AuthKind::Token, "Access token");
                                ui.selectable_value(&mut server.auth, AuthKind::Basic, "Username and password");
                            });
                        ui.end_row();

                        if server.auth == AuthKind::Basic {
                            ui.label("Username");
                            ui.text_edit_singleline(&mut server.username);
                            ui.end_row();
                        }
                        if server.auth != AuthKind::None {
                            ui.label(if server.auth == AuthKind::Token { "Token" } else { "Password" });
                            let saved = has_secret.get(&id).copied().unwrap_or(false);
                            let hint = if saved { "saved in Windows Credential Manager; type to replace" } else { "not saved yet" };
                            ui.add(egui::TextEdit::singleline(typed.entry(id.clone()).or_default()).password(true).hint_text(hint).desired_width(280.0));
                            ui.end_row();
                        }
                    });
                    if server.auth != AuthKind::None && server.url.trim_start().to_lowercase().starts_with("http://") {
                        ui.colored_label(Color32::from_rgb(180, 83, 9), "This address is not encrypted (http). Your sign-in would cross the network in plain text. Use https unless this is a trusted private network.");
                    }
                    ui.checkbox(&mut server.enabled, "Connect to this server");

                    ui.add_space(6.0);
                    ui.label(RichText::new("Topics").strong());
                    let mut remove_topic: Option<usize> = None;
                    for (ti, topic) in server.topics.iter_mut().enumerate() {
                        ui.horizontal(|ui| {
                            ui.checkbox(&mut topic.enabled, "");
                            ui.label(RichText::new(&topic.name).monospace());
                            ui.label("notify from priority");
                            ui.add(egui::DragValue::new(&mut topic.min_priority).range(1..=5)).on_hover_text("1 = everything, 3 = normal and above, 5 = urgent only. Quieter messages still appear in the list.");
                            if ui.small_button("Send test").on_hover_text("Publishes a test message to this topic. Everyone subscribed will see it.").clicked() {
                                actions.push(Action::SendTest(i, topic.name.clone()));
                            }
                            if ui.small_button("×").on_hover_text("Remove this topic").clicked() {
                                remove_topic = Some(ti);
                            }
                        });
                    }
                    if let Some(ti) = remove_topic {
                        server.topics.remove(ti);
                    }
                    ui.horizontal(|ui| {
                        let input = new_topic.entry(id.clone()).or_default();
                        let r = ui.add(egui::TextEdit::singleline(input).hint_text("topic name").desired_width(180.0));
                        let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        if ui.button("Add topic").clicked() || enter {
                            let name = input.trim().to_string();
                            match validate_topic(&name) {
                                Err(e) => {
                                    topic_error.insert(id.clone(), e);
                                }
                                Ok(()) if server.topics.iter().any(|t| t.name == name) => {
                                    topic_error.insert(id.clone(), "that topic is already listed".into());
                                }
                                Ok(()) => {
                                    server.topics.push(Topic { name, ..Topic::default() });
                                    input.clear();
                                    topic_error.remove(&id);
                                }
                            }
                        }
                    });
                    if let Some(e) = topic_error.get(&id) {
                        ui.colored_label(Color32::from_rgb(185, 28, 28), e);
                    }

                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui.button("Test connection").clicked() {
                            actions.push(Action::Check(i));
                        }
                        if ui.button("Delete server").clicked() {
                            actions.push(Action::RemoveServer(i));
                        }
                    });
                    if let Some((ok, text)) = test_result.get(&id) {
                        ui.colored_label(if *ok { Color32::from_rgb(21, 128, 61) } else { Color32::from_rgb(185, 28, 28) }, text);
                    }
                });
                ui.add_space(4.0);
            }
        });

        ui.separator();
        if !self.problems.is_empty() {
            for p in &self.problems {
                ui.colored_label(Color32::from_rgb(185, 28, 28), p);
            }
        }
        let dirty = self.dirty();
        ui.horizontal(|ui| {
            if ui.button("Add server").clicked() {
                let s = Server::new_blank();
                self.draft.servers.push(s);
            }
            if ui.add_enabled(dirty, egui::Button::new(RichText::new("Apply changes").strong())).clicked() {
                self.apply();
            }
            if ui.add_enabled(dirty, egui::Button::new("Revert")).clicked() {
                self.revert();
            }
            if dirty {
                ui.label(RichText::new("You have unsaved changes").weak());
            }
        });

        for action in actions {
            match action {
                Action::RemoveServer(i) => {
                    if i < self.draft.servers.len() {
                        let s = self.draft.servers.remove(i);
                        self.typed.remove(&s.id);
                    }
                }
                Action::Check(i) => {
                    let s = self.draft.servers[i].clone();
                    self.test_result.insert(s.id.clone(), (true, "Testing…".into()));
                    let typed = self.typed.get(&s.id).cloned();
                    self.core.check(s, typed);
                }
                Action::SendTest(i, topic) => {
                    let s = self.draft.servers[i].clone();
                    self.test_result.insert(s.id.clone(), (true, "Sending…".into()));
                    let typed = self.typed.get(&s.id).cloned();
                    self.core.send_test(s, topic, typed);
                }
            }
        }
    }

    fn startup_checkbox(&mut self, ui: &mut egui::Ui) {
        use crate::autostart::Autostart;
        let allowed = Autostart::allowed();
        let mut on = self.startup_on;
        let response = ui.add_enabled(allowed, egui::Checkbox::new(&mut on, "Start with Windows (hidden in the tray)"));
        if !allowed {
            response.on_disabled_hover_text("Not available in a debug build or a test profile.");
        } else if on != self.startup_on {
            let result = std::env::current_exe().map_err(anyhow::Error::from).and_then(|exe| Autostart::new().set_enabled(on, &exe));
            match result {
                Ok(()) => {
                    self.startup_on = on;
                    self.startup_error = None;
                }
                Err(e) => self.startup_error = Some(format!("Could not change the startup setting: {e:#}")),
            }
        }
        if let Some(e) = &self.startup_error {
            ui.colored_label(Color32::from_rgb(185, 28, 28), e);
        }
    }

    fn settings_tab(&mut self, ui: &mut egui::Ui) {
        let mut changed = false;
        ui.add_space(6.0);
        let mut paused = self.draft.general.paused;
        if ui.checkbox(&mut paused, "Pause notifications (messages are still collected in the list)").changed() {
            self.set_paused(paused);
        }
        self.startup_checkbox(ui);
        changed |= ui.checkbox(&mut self.draft.general.keep_history, "Keep the message list on this PC between runs").changed();
        ui.horizontal(|ui| {
            ui.label("Messages to keep");
            changed |=
                ui.add(egui::DragValue::new(&mut self.draft.general.history_limit).range(1..=crate::config::MAX_HISTORY_LIMIT)).changed();
        });
        if changed {
            if !self.draft.general.keep_history {
                let _ = std::fs::remove_file(&self.dirs.history_file);
            }
            self.save_general();
        }
        ui.add_space(10.0);
        ui.label(RichText::new("Where things are kept").strong());
        ui.label("Settings: topics and servers, no passwords.");
        ui.label("Passwords and tokens: Windows Credential Manager, entries named ntfy-tray.");
        ui.label("Message list and logs: this PC only, in your local profile folder. Logs never contain message text or topic names.");
        ui.horizontal(|ui| {
            if ui.button("Open settings folder").clicked()
                && let Some(dir) = self.dirs.config_file.parent()
            {
                let _ = open::that(dir);
            }
            if ui.button("Open log folder").clicked() {
                let _ = open::that(&self.dirs.log_dir);
            }
        });
        ui.add_space(10.0);
        ui.label(RichText::new(format!("ntfy-tray {}", env!("CARGO_PKG_VERSION"))).weak());
        for p in &self.problems {
            ui.colored_label(Color32::from_rgb(185, 28, 28), p);
        }
    }
}

fn status_line(server: &Server, status: Option<&ConnStatus>) -> (Color32, String) {
    let green = Color32::from_rgb(21, 128, 61);
    let amber = Color32::from_rgb(180, 83, 9);
    let red = Color32::from_rgb(185, 28, 28);
    let grey = Color32::GRAY;
    if !server.enabled {
        return (grey, "Switched off".into());
    }
    if server.active_topics().is_empty() {
        return (grey, "No topics switched on".into());
    }
    match status {
        None | Some(ConnStatus::Stopped) => (grey, "Not connected".into()),
        Some(ConnStatus::Connecting) => (amber, "Connecting…".into()),
        Some(ConnStatus::Connected) => (green, "Connected".into()),
        Some(ConnStatus::Retrying { reason, in_secs }) => (red, format!("Problem: {reason}. Trying again in {in_secs}s.")),
        Some(ConnStatus::Invalid { reason }) => (red, format!("Problem: {reason}.")),
        Some(ConnStatus::AuthRefused { code, in_secs }) => {
            (red, format!("The server refused the sign-in (HTTP {code}). Check the token or password. Trying again in {in_secs}s."))
        }
    }
}

fn local_time(t: i64) -> String {
    DateTime::from_timestamp(t, 0).map(|d| d.with_timezone(&Local).format("%d/%m/%Y %H:%M").to_string()).unwrap_or_default()
}

fn note_card(ui: &mut egui::Ui, note: &Note) {
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(local_time(note.time)).weak());
            ui.label(RichText::new(format!("{} · {}", note.server_name, note.topic)).weak());
            match note.priority {
                1 | 2 => {
                    ui.label(RichText::new("low").weak());
                }
                4 => {
                    ui.label(RichText::new("high").color(Color32::from_rgb(180, 83, 9)).strong());
                }
                5 => {
                    ui.label(RichText::new("URGENT").color(Color32::from_rgb(185, 28, 28)).strong());
                }
                _ => {}
            }
        });
        ui.label(RichText::new(note.heading()).strong());
        if !note.message.is_empty() {
            ui.label(&note.message);
        }
        if !note.tags.is_empty() {
            ui.label(RichText::new(note.tags.join(", ")).weak().small());
        }
        let has_buttons = note.click.is_some() || !note.actions.is_empty();
        if has_buttons {
            ui.horizontal(|ui| {
                if let Some(url) = &note.click
                    && ui.small_button("Open link").on_hover_text(url).clicked()
                {
                    open_url(url);
                }
                for a in &note.actions {
                    if ui.small_button(&a.label).on_hover_text(&a.url).clicked() {
                        open_url(&a.url);
                    }
                }
            });
        }
    });
}

impl eframe::App for NtfyApp {
    /// Runs on every wake-up, including while the window is hidden. This is where messages and tray clicks are handled.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_tray(ctx);
        if let Some(until) = self.hide_until {
            if Instant::now() < until {
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                ctx.request_repaint_after(Duration::from_millis(100));
            } else {
                self.hide_until = None;
            }
        }
        self.drain_events();
        self.refresh_tray();
        if self.history.is_dirty() && self.last_save.elapsed() >= HISTORY_SAVE_EVERY {
            self.save_history(false);
        }
        if ctx.input(|i| i.viewport().close_requested()) && !self.quitting {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }
        // Statuses show countdowns and the history grows while hidden, so check back now and then.
        ctx.request_repaint_after(Duration::from_secs(2));
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let unread_note = if self.history.unread() > 0 { format!(" ({})", self.history.unread()) } else { String::new() };
        egui::Panel::top("tabs").show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.tab, Tab::Messages, format!("Messages{unread_note}"));
                ui.selectable_value(&mut self.tab, Tab::Servers, "Servers and topics");
                ui.selectable_value(&mut self.tab, Tab::Settings, "Settings");
            });
            ui.add_space(4.0);
        });
        egui::CentralPanel::default().show(ui, |ui| {
            self.banner(ui);
            match self.tab {
                Tab::Messages => self.messages_tab(ui),
                Tab::Servers => self.servers_tab(ui),
                Tab::Settings => self.settings_tab(ui),
            }
        });
    }
}

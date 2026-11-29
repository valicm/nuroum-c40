//! The window, in GTK 4 and libadwaita, drawn from [`App`]'s state.
//!
//! Widgets are built once ([`View::build`]) and brought up to date by [`Ui::sync`]
//! after everything that can change the state: news from a worker, the preview or the
//! microphone watcher (`tick`), a timer, and every user action. Setting a widget's
//! value in `sync` fires its change signal; every handler goes through [`Ui::act`],
//! which ignores signals while `sync` runs, so only the user's own changes reach the
//! camera. Rows whose content depends on the update flow (Device page) are described
//! as data ([`RowDesc`]) and rebuilt only when that description changes.

use crate::Wake;
use crate::app::{self, App, DONT_SUSPEND, Hold, Stage, UpdateUi, WHILE_UPDATING, idx};
use crate::preview::State;
use adw::prelude::*;
use gtk::{gdk, gio, glib};
use nuroum_c40::camera::{Range, SETTINGS, UDEV_HINT};
use nuroum_c40::dfu::{Failure, Progress};
use nuroum_c40::firmware;
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub const APP_ID: &str = "io.github.valicm.NuroumC40";

const MODE_LABELS: &[&str] = &["Panorama (full 120°)", "Auto framing", "Speaker tracking (experimental)"];
const LEVEL_LABELS: &[&str] = &["Mild", "Medium", "Severe"];
const EXPOSURE_LABELS: &[&str] = &["Auto", "Shutter priority"];
const POWER_LABELS: &[&str] = &["50 Hz", "60 Hz"];

const CSS: &str = "
.preview-frame { border-radius: 14px; background-color: alpha(currentColor, 0.05); }
.preview-frame.live { background-color: black; }
.stats { padding: 4px 12px; border-radius: 999px; font-size: smaller; font-feature-settings: \"tnum\"; }
.alert-card { padding: 14px 16px; }
.alert-card.warning { background-color: alpha(@warning_color, 0.14); }
.alert-card.error { background-color: alpha(@error_color, 0.14); }
.alert-card.accent { background-color: alpha(@accent_color, 0.12); }
.alert-card progressbar trough, .alert-card progressbar progress { min-height: 8px; }
";

/// What the user asked for from the command line.
pub struct Options {
    pub screenshot: Option<PathBuf>,
    pub simulate: bool,
    pub stage: Stage,
    pub size: (i32, i32),
    /// The settings page to show first: camera, audio or device.
    pub page: Option<String>,
    pub installing: Arc<AtomicBool>,
}

/// Build the window, or show the one this process already has (a second launch of
/// the app activates the first).
pub fn activate(gapp: &adw::Application, opts: &RefCell<Option<Options>>) {
    if let Some(w) = gapp.active_window() {
        w.present();
        return;
    }
    let Some(opts) = opts.borrow_mut().take() else { return };
    if let Some(display) = gdk::Display::default() {
        let css = gtk::CssProvider::new();
        css.load_from_string(CSS);
        gtk::style_context_add_provider_for_display(&display, &css, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
    }

    // Wakes the main loop from the worker, preview and microphone threads. Never
    // blocks: the channel is unbounded.
    let (tx, rx) = async_channel::unbounded::<()>();
    let wake: Wake = Arc::new(move || {
        let _ = tx.try_send(());
    });
    let app = App::new(wake, opts.screenshot.clone(), opts.simulate, opts.stage, opts.installing.clone());
    let view = View::build(gapp, opts.size, opts.simulate);
    // A toplevel doesn't draw itself into a paintable; its child does. The window's
    // first child holds the content and any open dialog.
    let shot = opts.screenshot.is_some().then(|| gtk::WidgetPaintable::new(view.window.first_child().as_ref()));
    let ui = Rc::new(Ui { app: RefCell::new(app), view, install_flag: opts.installing, shot });
    ui.connect(gapp);

    let u = ui.clone();
    glib::spawn_future_local(async move {
        while rx.recv().await.is_ok() {
            // One pass covers everything sent meanwhile.
            while rx.try_recv().is_ok() {}
            u.tick();
        }
    });
    // Keeps the polls (another program's update, the camera's mode) going without
    // news, also while the window is hidden.
    let u = ui.clone();
    glib::timeout_add_local(Duration::from_millis(500), move || {
        u.tick();
        glib::ControlFlow::Continue
    });
    let about = opts.page.as_deref() == Some("about");
    if let Some(page) = opts.page.as_deref().filter(|_| !about) {
        ui.view.pages.set_visible_child_name(page);
    }
    ui.sync();
    ui.view.window.present();
    // For the screenshot self-test: the About dialog over the window.
    if about {
        about_dialog().present(Some(&ui.view.window));
    }
}

// ------------------------------------------------------------------ rows as data

/// A row of a group whose content follows the update flow and the camera's state.
#[derive(Clone, PartialEq)]
struct RowDesc {
    title: String,
    subtitle: String,
    /// Icon name and style class.
    icon: Option<(&'static str, &'static str)>,
    suffix: Vec<Suffix>,
}

#[derive(Clone, PartialEq)]
enum Suffix {
    /// A value, with an optional style class.
    Text(String, &'static str),
    Spinner,
    Button { label: &'static str, action: Action, sensitive: bool, tooltip: String, style: &'static str },
}

#[derive(Clone, Copy, PartialEq)]
enum Action {
    CheckFirmware,
    Prepare,
    RetryPrepare,
    AskInstall,
    Dismiss,
    SaveProfile,
    Reconnect,
}

fn row(title: impl Into<String>, subtitle: impl Into<String>) -> RowDesc {
    RowDesc { title: title.into(), subtitle: subtitle.into(), icon: None, suffix: Vec::new() }
}

impl RowDesc {
    fn icon(mut self, name: &'static str, class: &'static str) -> Self {
        self.icon = Some((name, class));
        self
    }
    fn text(mut self, t: impl Into<String>, class: &'static str) -> Self {
        self.suffix.push(Suffix::Text(t.into(), class));
        self
    }
    fn spinner(mut self) -> Self {
        self.suffix.push(Suffix::Spinner);
        self
    }
    fn button(mut self, label: &'static str, action: Action, sensitive: bool, tooltip: impl Into<String>, style: &'static str) -> Self {
        self.suffix.push(Suffix::Button { label, action, sensitive, tooltip: tooltip.into(), style });
        self
    }
}

/// A group whose rows are rebuilt from [`RowDesc`]s when they change.
struct DynGroup {
    group: adw::PreferencesGroup,
    rows: RefCell<Vec<adw::ActionRow>>,
    last: RefCell<Vec<RowDesc>>,
}

impl DynGroup {
    fn new(title: &str, description: &str) -> Self {
        let group = adw::PreferencesGroup::builder().title(title).build();
        if !description.is_empty() {
            group.set_description(Some(description));
        }
        Self { group, rows: RefCell::default(), last: RefCell::default() }
    }
}

// ------------------------------------------------------------------ settings rows

enum Kind {
    Combo(adw::ComboRow),
    Switch(adw::SwitchRow),
    Slider { scale: gtk::Scale, reset: gtk::Button, log: bool, range: Rc<Cell<Option<Range>>> },
}

/// The row of one camera setting.
struct Control {
    /// Index into SETTINGS.
    i: usize,
    row: adw::ActionRow,
    kind: Kind,
    subtitle: &'static str,
    /// Exists on some firmware only: hidden until the camera has answered for it.
    optional: bool,
}

/// What a setting's row looks like.
enum Spec {
    Combo(&'static [&'static str]),
    Switch,
    Slider { log: bool },
}

/// A slider's position for camera value `v` (logarithmic sliders move over ln v).
fn to_pos(v: i64, log: bool) -> f64 {
    if log { (v.max(1) as f64).ln() } else { v as f64 }
}

fn from_pos(x: f64, log: bool) -> f64 {
    if log { x.exp() } else { x }
}

/// The camera's raw value as the signed number its range is given in.
fn signed(v: u32, r: Range) -> i64 {
    if r.min < 0 { v as i32 as i64 } else { v as i64 }
}

fn first_line(s: &str) -> &str {
    s.lines().next().unwrap_or_default()
}

// ------------------------------------------------------------------ cards

/// A message card at the top of the settings panel.
struct Card {
    root: gtk::Box,
    title: gtk::Label,
    body: gtk::Label,
    hint: gtk::Label,
    button: gtk::Button,
}

impl Card {
    fn new(style: &str, button: &str) -> Self {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 6);
        root.add_css_class("card");
        root.add_css_class("alert-card");
        root.add_css_class(style);
        let label = |classes: &[&str]| {
            let l = gtk::Label::builder().wrap(true).xalign(0.0).selectable(true).build();
            l.set_wrap_mode(gtk::pango::WrapMode::WordChar);
            for c in classes {
                l.add_css_class(c);
            }
            l
        };
        let title = label(&["heading"]);
        let body = label(&[]);
        let hint = label(&["monospace", "caption"]);
        let button = gtk::Button::builder().label(button).halign(gtk::Align::Start).margin_top(6).build();
        button.add_css_class("pill");
        button.add_css_class("suggested-action");
        root.append(&title);
        root.append(&body);
        root.append(&hint);
        root.append(&button);
        Self { root, title, body, hint, button }
    }

    fn show(&self, title: &str, body: &str, hint: &str, button: bool) {
        self.root.set_visible(true);
        self.title.set_label(title);
        self.body.set_label(body);
        self.body.set_visible(!body.is_empty());
        self.hint.set_label(hint);
        self.hint.set_visible(!hint.is_empty());
        self.button.set_visible(button);
    }
}

/// This app's install, while it runs.
struct InstallCard {
    root: gtk::Box,
    title: gtk::Label,
    stage: gtk::Label,
    spinner: gtk::Spinner,
    progress: gtk::ProgressBar,
    notes: gtk::Label,
}

impl InstallCard {
    fn new() -> Self {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
        root.add_css_class("card");
        root.add_css_class("alert-card");
        root.add_css_class("accent");
        let title = gtk::Label::builder().xalign(0.0).wrap(true).build();
        title.add_css_class("heading");
        let line = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let spinner = gtk::Spinner::new();
        let stage = gtk::Label::builder().xalign(0.0).wrap(true).hexpand(true).build();
        line.append(&spinner);
        line.append(&stage);
        let progress = gtk::ProgressBar::builder().show_text(true).build();
        let notes = gtk::Label::builder().xalign(0.0).wrap(true).selectable(true).build();
        notes.add_css_class("warning");
        root.append(&title);
        root.append(&line);
        root.append(&progress);
        root.append(&notes);
        Self { root, title, stage, spinner, progress, notes }
    }
}

/// The install confirmation while it is open.
struct Confirm {
    dialog: adw::Dialog,
    install: gtk::Button,
    understood: gtk::CheckButton,
    allow_sleep: gtk::CheckButton,
    stay: gtk::Label,
    wait: gtk::Label,
}

// ------------------------------------------------------------------ the view

struct View {
    window: adw::ApplicationWindow,
    toasts: adw::ToastOverlay,
    title: adw::WindowTitle,
    pages: adw::ViewStack,
    // preview
    play: gtk::Button,
    resolution: gtk::DropDown,
    resolutions: gtk::StringList,
    shown_modes: RefCell<Vec<(u32, u32)>>,
    fps: gtk::DropDown,
    fps_list: gtk::StringList,
    shown_fps: RefCell<Vec<u32>>,
    frame: gtk::Overlay,
    aspect: gtk::AspectFrame,
    stack: gtk::Stack,
    picture: gtk::Picture,
    status: adw::StatusPage,
    status_spinner: gtk::Spinner,
    status_button: gtk::Button,
    /// What `status_button` does now.
    status_action: Cell<StatusAction>,
    stats: gtk::Label,
    generation: Cell<u64>,
    refresh: gtk::Button,
    reconnect_action: gio::SimpleAction,
    refresh_action: gio::SimpleAction,
    // settings panel
    alerts: gtk::Box,
    hid_card: Card,
    hold_card: Card,
    install_card: InstallCard,
    controls: Vec<Control>,
    /// Groups of camera controls: insensitive while the app keeps off the camera.
    camera_groups: Vec<adw::PreferencesGroup>,
    /// Groups hidden when none of their rows are shown.
    optional_groups: Vec<(adw::PreferencesGroup, Vec<usize>)>,
    mic: adw::SwitchRow,
    mic_icon: gtk::Image,
    reset_audio: gtk::Button,
    camera_info: DynGroup,
    firmware: DynGroup,
    startup: DynGroup,
    confirm: RefCell<Option<Confirm>>,
    /// Set while `sync` writes to the widgets: their change signals are then ignored.
    syncing: Cell<bool>,
}

#[derive(Clone, Copy, PartialEq)]
enum StatusAction {
    StartPreview,
    Reconnect,
}

impl View {
    fn build(gapp: &adw::Application, size: (i32, i32), simulate: bool) -> Self {
        // ---- preview pane
        let picture = gtk::Picture::builder().content_fit(gtk::ContentFit::Contain).can_shrink(true).hexpand(true).vexpand(true).build();
        let status_spinner = gtk::Spinner::builder().width_request(32).height_request(32).build();
        let status_button = gtk::Button::builder().halign(gtk::Align::Center).build();
        status_button.add_css_class("pill");
        status_button.add_css_class("suggested-action");
        let status_child = gtk::Box::new(gtk::Orientation::Vertical, 12);
        status_child.append(&status_spinner);
        status_child.append(&status_button);
        let status = adw::StatusPage::builder().icon_name("camera-web-symbolic").child(&status_child).build();
        status.add_css_class("compact");
        let stack = gtk::Stack::builder().transition_type(gtk::StackTransitionType::Crossfade).build();
        stack.add_named(&picture, Some("picture"));
        stack.add_named(&status, Some("status"));
        let stats = gtk::Label::builder().halign(gtk::Align::Start).valign(gtk::Align::End).margin_start(12).margin_bottom(12).build();
        stats.add_css_class("osd");
        stats.add_css_class("stats");
        let frame = gtk::Overlay::builder().child(&stack).build();
        frame.add_overlay(&stats);
        frame.add_css_class("preview-frame");
        frame.set_overflow(gtk::Overflow::Hidden);
        // Hugs the picture: the frame keeps the video's aspect ratio, centred in the pane.
        let aspect = gtk::AspectFrame::builder()
            .child(&frame)
            .ratio(16.0 / 9.0)
            .obey_child(false)
            .hexpand(true)
            .vexpand(true)
            .margin_start(12)
            .margin_end(12)
            .margin_bottom(12)
            .margin_top(6)
            .build();

        let play = gtk::Button::from_icon_name("media-playback-start-symbolic");
        let resolutions = gtk::StringList::new(&[]);
        let resolution = gtk::DropDown::new(Some(resolutions.clone()), gtk::Expression::NONE);
        resolution.set_tooltip_text(Some("Preview resolution"));
        let fps_list = gtk::StringList::new(&[]);
        let fps = gtk::DropDown::new(Some(fps_list.clone()), gtk::Expression::NONE);
        fps.set_tooltip_text(Some("Preview frame rate"));
        let title = adw::WindowTitle::new("Nuroum C40", "");

        let menu = gio::Menu::new();
        let camera_section = gio::Menu::new();
        camera_section.append(Some("_Reconnect"), Some("win.reconnect"));
        camera_section.append(Some("Read _Settings Again"), Some("win.refresh"));
        menu.append_section(None, &camera_section);
        let app_section = gio::Menu::new();
        app_section.append(Some("_About Nuroum C40"), Some("win.about"));
        menu.append_section(None, &app_section);
        let menu_button = gtk::MenuButton::builder().icon_name("open-menu-symbolic").menu_model(&menu).primary(true).tooltip_text("Main menu").build();
        let refresh = gtk::Button::builder().icon_name("view-refresh-symbolic").build();
        let sidebar_toggle = gtk::ToggleButton::builder().icon_name("sidebar-show-right-symbolic").tooltip_text("Settings").build();

        let header = adw::HeaderBar::new();
        header.set_title_widget(Some(&title));
        header.pack_start(&play);
        header.pack_start(&resolution);
        header.pack_start(&fps);
        header.pack_end(&sidebar_toggle);
        header.pack_end(&menu_button);
        header.pack_end(&refresh);
        let content = adw::ToolbarView::new();
        content.add_top_bar(&header);
        if simulate {
            let banner = adw::Banner::new("Simulation: the app pretends the camera runs V1.0.0.0. Nothing is sent to it.");
            banner.set_use_markup(false);
            banner.set_revealed(true);
            content.add_top_bar(&banner);
        }
        content.set_content(Some(&aspect));

        // ---- settings panel
        let hid_card = Card::new("error", "Reconnect");
        let hold_card = Card::new("warning", "Reconnect");
        let install_card = InstallCard::new();
        let alert_box = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(12).margin_start(12).margin_end(12).margin_top(12).build();
        alert_box.append(&install_card.root);
        alert_box.append(&hold_card.root);
        alert_box.append(&hid_card.root);
        let alerts = alert_box;

        let mut controls = Vec::new();
        let mut add = |group: &adw::PreferencesGroup, name: &str, spec: Spec, subtitle: &'static str, optional: bool| {
            let i = idx(name);
            let s = &SETTINGS[i];
            let (row, kind): (adw::ActionRow, Kind) = match spec {
                Spec::Combo(labels) => {
                    let r = adw::ComboRow::builder().title(s.label).model(&gtk::StringList::new(labels)).build();
                    (r.clone().upcast(), Kind::Combo(r))
                }
                Spec::Switch => {
                    let r = adw::SwitchRow::builder().title(s.label).build();
                    (r.clone().upcast(), Kind::Switch(r))
                }
                Spec::Slider { log } => {
                    let r = adw::ActionRow::builder().title(s.label).build();
                    let scale = gtk::Scale::builder()
                        .orientation(gtk::Orientation::Horizontal)
                        .draw_value(true)
                        .value_pos(gtk::PositionType::Left)
                        .digits(0)
                        .width_request(170)
                        .valign(gtk::Align::Center)
                        .build();
                    if log {
                        scale.set_format_value_func(|_, x| format!("{}", x.exp().round()));
                        // digits(0) would round the position, which is ln of the value,
                        // to whole numbers: only e^k could be picked.
                        scale.set_round_digits(-1);
                    }
                    let reset = gtk::Button::builder().icon_name("edit-undo-symbolic").valign(gtk::Align::Center).build();
                    reset.add_css_class("flat");
                    reset.add_css_class("circular");
                    r.add_suffix(&scale);
                    r.add_suffix(&reset);
                    (r, Kind::Slider { scale, reset, log, range: Rc::default() })
                }
            };
            row.set_use_markup(false);
            row.set_tooltip_text(Some(&tooltip(s.help)));
            group.add(&row);
            controls.push(Control { i, row, kind, subtitle, optional });
        };

        let group = |title: &str, description: &str| {
            let g = adw::PreferencesGroup::builder().title(title).build();
            if !description.is_empty() {
                g.set_description(Some(description));
            }
            g
        };
        // Camera page
        let framing = group("Framing", "");
        add(&framing, "mode", Spec::Combo(MODE_LABELS), "", false);
        add(&framing, "zoom", Spec::Slider { log: false }, "", true);
        let picture_group = group("Picture", "");
        add(&picture_group, "hdr", Spec::Switch, "Brighter shadows and highlights; not at 60 fps", false);
        add(&picture_group, "brightness", Spec::Slider { log: false }, "", false);
        add(&picture_group, "contrast", Spec::Slider { log: false }, "", true);
        add(&picture_group, "saturation", Spec::Slider { log: false }, "", true);
        add(&picture_group, "hue", Spec::Slider { log: false }, "", true);
        let exposure = group("Exposure", "");
        add(&exposure, "exposure-mode", Spec::Combo(EXPOSURE_LABELS), "", true);
        add(&exposure, "exposure", Spec::Slider { log: true }, "", true);
        add(
            &exposure,
            "power-line",
            Spec::Combo(POWER_LABELS),
            "Use your mains frequency to avoid flicker. 50 Hz limits the camera to 25 or 50 fps.",
            false,
        );
        let orientation = group("Orientation", "");
        add(&orientation, "mirror", Spec::Switch, "Flip the picture left to right", false);
        add(&orientation, "flip", Spec::Switch, "For a camera mounted upside down", false);
        add(&orientation, "osd-mirror", Spec::Switch, "Mirror the camera's on-screen menu", false);
        let camera_page = adw::PreferencesPage::new();
        for g in [&framing, &picture_group, &exposure, &orientation] {
            camera_page.add(g);
        }

        // Audio page
        let mic_group = group(
            "Microphone",
            "The camera ignores the computer's mute-light command, so its light follows only its own mute button and the remote.",
        );
        let mic = adw::SwitchRow::builder().title("Mute microphone").build();
        mic.set_use_markup(false);
        mic.set_tooltip_text(Some(
            "System default microphone. Muting it silences the microphone for every app that records through the desktop's sound system (PipeWire). The camera itself ignores the computer's mute on firmware V1.100; its own mute button and the remote mute inside the camera.",
        ));
        let mic_icon = gtk::Image::from_icon_name("audio-input-microphone-symbolic");
        mic.add_prefix(&mic_icon);
        mic_group.add(&mic);
        let processing = group("Microphone processing", "Only firmware V1.0.0.0 has these.");
        add(&processing, "noise", Spec::Combo(LEVEL_LABELS), "", true);
        add(&processing, "reverb", Spec::Combo(LEVEL_LABELS), "", true);
        add(&processing, "echo", Spec::Combo(LEVEL_LABELS), "", true);
        let reset_audio = gtk::Button::builder().label("Reset").valign(gtk::Align::Center).tooltip_text("Reset microphone processing to its defaults").build();
        reset_audio.add_css_class("flat");
        processing.set_header_suffix(Some(&reset_audio));
        let audio_page = adw::PreferencesPage::new();
        audio_page.add(&mic_group);
        audio_page.add(&processing);

        // Device page
        let camera_info = DynGroup::new("Camera", "");
        let firmware = DynGroup::new("Firmware", "");
        let startup = DynGroup::new(
            "Start-up profile",
            "Zoom, brightness and exposure reset on every power cycle. The background service applies the saved profile at login and whenever the camera connects. HDR is never part of a profile.",
        );
        let device_page = adw::PreferencesPage::new();
        device_page.add(&camera_info.group);
        device_page.add(&firmware.group);
        device_page.add(&startup.group);

        let pages = adw::ViewStack::new();
        pages.set_vexpand(true);
        pages.add_titled_with_icon(&camera_page, Some("camera"), "Camera", "camera-web-symbolic");
        pages.add_titled_with_icon(&audio_page, Some("audio"), "Audio", "audio-input-microphone-symbolic");
        pages.add_titled_with_icon(&device_page, Some("device"), "Device", "computer-symbolic");
        let switcher = adw::ViewSwitcher::builder().stack(&pages).policy(adw::ViewSwitcherPolicy::Wide).build();
        // The window's buttons share the header with the panel's title; the page
        // switcher gets a bar of its own, so its labels always fit.
        let sidebar_header = adw::HeaderBar::new();
        sidebar_header.set_title_widget(Some(&adw::WindowTitle::new("Settings", "")));
        let switcher_bar = gtk::Box::builder().halign(gtk::Align::Center).margin_bottom(6).build();
        switcher_bar.append(&switcher);
        let sidebar_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
        sidebar_box.append(&alerts);
        sidebar_box.append(&pages);
        let sidebar = adw::ToolbarView::new();
        sidebar.add_top_bar(&sidebar_header);
        sidebar.add_top_bar(&switcher_bar);
        sidebar.set_content(Some(&sidebar_box));

        let split = adw::OverlaySplitView::builder()
            .sidebar_position(gtk::PackType::End)
            .min_sidebar_width(380.0)
            .max_sidebar_width(460.0)
            .sidebar_width_fraction(0.36)
            .content(&content)
            .sidebar(&sidebar)
            .build();
        split.bind_property("collapsed", &sidebar_toggle, "visible").sync_create().build();
        split.bind_property("show-sidebar", &sidebar_toggle, "active").bidirectional().sync_create().build();
        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&split));

        let window = adw::ApplicationWindow::builder()
            .application(gapp)
            .title("Nuroum C40")
            .default_width(size.0)
            .default_height(size.1)
            .width_request(360)
            .height_request(480)
            .content(&toasts)
            .build();
        let narrow = adw::Breakpoint::new(adw::BreakpointCondition::new_length(adw::BreakpointConditionLengthType::MaxWidth, 860.0, adw::LengthUnit::Sp));
        narrow.add_setter(&split, "collapsed", Some(&true.to_value()));
        window.add_breakpoint(narrow);

        let reconnect_action = gio::SimpleAction::new("reconnect", None);
        let refresh_action = gio::SimpleAction::new("refresh", None);
        window.add_action(&reconnect_action);
        window.add_action(&refresh_action);
        refresh.set_action_name(Some("win.refresh"));

        Self {
            window,
            toasts,
            title,
            pages,
            play,
            resolution,
            resolutions,
            shown_modes: RefCell::default(),
            fps,
            fps_list,
            shown_fps: RefCell::default(),
            frame,
            aspect,
            stack,
            picture,
            status,
            status_spinner,
            status_button,
            status_action: Cell::new(StatusAction::StartPreview),
            stats,
            generation: Cell::new(u64::MAX),
            refresh,
            reconnect_action,
            refresh_action,
            alerts,
            hid_card,
            hold_card,
            install_card,
            controls,
            camera_groups: vec![framing, picture_group, exposure.clone(), orientation, mic_group, processing.clone()],
            optional_groups: vec![(processing, vec![idx("noise"), idx("reverb"), idx("echo")])],
            mic,
            mic_icon,
            reset_audio,
            camera_info,
            firmware,
            startup,
            confirm: RefCell::default(),
            syncing: Cell::new(false),
        }
    }
}

/// A setting's command-line help as a tooltip: starts with a capital letter.
fn tooltip(help: &str) -> String {
    let mut c = help.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

// ------------------------------------------------------------------ state + view

pub struct Ui {
    app: RefCell<App>,
    view: View,
    /// Set by the worker while a real install runs (see `main`).
    install_flag: Arc<AtomicBool>,
    /// `--screenshot`: follows what the window draws, from its first frame on.
    shot: Option<gtk::WidgetPaintable>,
}

impl Ui {
    /// Run a user action on the state and redraw. Ignored while `sync` writes to the
    /// widgets (those changes are the state's own, not the user's).
    fn act(self: &Rc<Self>, f: impl FnOnce(&mut App)) {
        if self.view.syncing.get() {
            return;
        }
        let Ok(mut app) = self.app.try_borrow_mut() else { return };
        f(&mut app);
        drop(app);
        self.sync();
    }

    fn run(self: &Rc<Self>, a: Action) {
        self.act(|app| match a {
            Action::CheckFirmware => app.check_firmware(),
            Action::Prepare => app.prepare_firmware(),
            Action::RetryPrepare => app.retry_prepare(),
            Action::AskInstall => app.ask_install(),
            Action::Dismiss => app.dismiss_result(),
            Action::SaveProfile => app.save_profile(),
            Action::Reconnect => app.reconnect(true),
        });
    }

    fn tick(self: &Rc<Self>) {
        let mut capture = None;
        if let Ok(mut app) = self.app.try_borrow_mut() {
            app.tick();
            if app.screenshot.is_some() && app.selftest_ready() {
                capture = app.screenshot.take();
            }
        }
        self.sync();
        if let Some(path) = capture {
            if let Err(e) = self.capture(&path) {
                eprintln!("screenshot {}: {e}", path.display());
            }
            // A window closes its open dialog first, not itself.
            if let Some(dialog) = self.view.window.visible_dialog() {
                dialog.force_close();
            }
            self.view.window.close();
        }
    }

    /// `--screenshot`: the window as drawn now, as a PNG file.
    fn capture(&self, path: &Path) -> Result<(), String> {
        let w = &self.view.window;
        let paintable = self.shot.as_ref().ok_or("no paintable")?;
        let child = paintable.widget().ok_or("no widget")?;
        let (width, height) = (child.width(), child.height());
        let snapshot = gtk::Snapshot::new();
        // The window paints its own background, under its child: libadwaita's window
        // colour for the current style.
        let dark = adw::StyleManager::default().is_dark();
        let bg = if dark { gdk::RGBA::new(0.133, 0.133, 0.149, 1.0) } else { gdk::RGBA::new(0.98, 0.98, 0.984, 1.0) };
        snapshot.append_color(&bg, &gtk::graphene::Rect::new(0.0, 0.0, width as f32, height as f32));
        paintable.snapshot(&snapshot, width as f64, height as f64);
        let node = snapshot.to_node().ok_or("nothing drawn")?;
        let renderer = w.renderer().ok_or("no renderer")?;
        let bounds = gtk::graphene::Rect::new(0.0, 0.0, width as f32, height as f32);
        renderer.render_texture(node, Some(&bounds)).save_to_png(path).map_err(|e| e.to_string())
    }

    fn connect(self: &Rc<Self>, gapp: &adw::Application) {
        let v = &self.view;
        for c in &v.controls {
            let i = c.i;
            let s = &SETTINGS[i];
            match &c.kind {
                Kind::Combo(r) => {
                    let ui = self.clone();
                    r.connect_selected_notify(move |r| {
                        let Some(&(_, v)) = s.choices.get(r.selected() as usize) else { return };
                        ui.act(|app| {
                            if app.value(s.name) != Some(v) {
                                app.set(i, v);
                            }
                        });
                    });
                }
                Kind::Switch(r) => {
                    let ui = self.clone();
                    r.connect_active_notify(move |r| {
                        let v = r.is_active() as u32;
                        ui.act(|app| {
                            if app.value(s.name) != Some(v) {
                                app.set(i, v);
                            }
                        });
                    });
                }
                Kind::Slider { scale, reset, log, range } => {
                    let (ui, range2, log) = (self.clone(), range.clone(), *log);
                    scale.connect_value_changed(move |sc| {
                        let Some(r) = range2.get() else { return };
                        let step = r.step.max(1) as f64;
                        let x = from_pos(sc.value(), log);
                        let v = (r.min as f64 + ((x - r.min as f64) / step).round() * step).clamp(r.min as f64, r.max as f64) as i64;
                        ui.act(|app| {
                            if app.value(s.name).map(|c| signed(c, r)) != Some(v) {
                                app.set(i, v as u32);
                            }
                        });
                    });
                    let (ui, range) = (self.clone(), range.clone());
                    reset.connect_clicked(move |_| {
                        let Some(r) = range.get() else { return };
                        ui.act(|app| app.set(i, r.default as u32));
                    });
                }
            }
        }
        let ui = self.clone();
        v.mic.connect_active_notify(move |r| {
            let m = r.is_active();
            ui.act(|app| {
                if app.mic_muted() != Some(m) {
                    app.set_mic(m);
                }
            });
        });
        let ui = self.clone();
        v.reset_audio.connect_clicked(move |_| ui.act(App::reset_audio));
        let ui = self.clone();
        v.play.connect_clicked(move |_| ui.act(App::toggle_preview));
        let ui = self.clone();
        v.resolution.connect_selected_notify(move |d| {
            let n = d.selected() as usize;
            ui.act(|app| app.select_mode(n));
        });
        let ui = self.clone();
        v.fps.connect_selected_notify(move |d| {
            let n = d.selected() as usize;
            ui.act(|app| {
                if let Some(&f) = app.modes.get(app.mode_idx).and_then(|m| m.fps.get(n)) {
                    app.select_fps(f);
                }
            });
        });
        let ui = self.clone();
        v.status_button.connect_clicked(move |_| match ui.view.status_action.get() {
            StatusAction::StartPreview => ui.act(App::toggle_preview),
            StatusAction::Reconnect => ui.run(Action::Reconnect),
        });
        for b in [&v.hid_card.button, &v.hold_card.button] {
            let ui = self.clone();
            b.connect_clicked(move |_| ui.run(Action::Reconnect));
        }
        let ui = self.clone();
        v.reconnect_action.connect_activate(move |_, _| ui.run(Action::Reconnect));
        let ui = self.clone();
        v.refresh_action.connect_activate(move |_, _| ui.act(App::refresh));

        let about = gio::SimpleAction::new("about", None);
        let window = v.window.clone();
        about.connect_activate(move |_, _| about_dialog().present(Some(&window)));
        v.window.add_action(&about);
        let close = gio::SimpleAction::new("close", None);
        let window = v.window.clone();
        close.connect_activate(move |_, _| window.close());
        v.window.add_action(&close);
        gapp.set_accels_for_action("win.refresh", &["F5", "<Ctrl>r"]);
        gapp.set_accels_for_action("win.reconnect", &["<Ctrl><Shift>r"]);
        gapp.set_accels_for_action("win.close", &["<Ctrl>w", "<Ctrl>q"]);

        // Closing the window would kill the transfer part-way; refuse until it is done.
        let ui = self.clone();
        v.window.connect_close_request(move |_| {
            let installing = ui.install_flag.load(Ordering::SeqCst) || ui.app.try_borrow().is_ok_and(|a| a.installing() && !a.simulate);
            if installing {
                ui.toast("A firmware update is running. Wait for it to finish before closing the app.", true);
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
    }

    fn toast(&self, msg: &str, error: bool) {
        let t = adw::Toast::new(msg);
        t.set_use_markup(false);
        t.set_timeout(if error { 6 } else { 3 });
        if error {
            t.set_priority(adw::ToastPriority::High);
        }
        self.view.toasts.add_toast(t);
    }

    /// Bring every widget up to date with the state.
    fn sync(self: &Rc<Self>) {
        let Ok(mut app) = self.app.try_borrow_mut() else { return };
        let notes = std::mem::take(&mut app.notes);
        let mic = app.mic_muted();
        self.view.syncing.set(true);
        self.draw(&app, mic);
        self.view.syncing.set(false);
        drop(app);
        for (msg, error) in notes {
            self.toast(&msg, error);
        }
    }

    fn draw(self: &Rc<Self>, app: &App, mic: Option<bool>) {
        let v = &self.view;
        let busy = app.busy();

        // Title and actions.
        let subtitle = match &app.info {
            Some(i) => {
                let fw = match &app.version {
                    _ if app.simulate => app::SIMULATED_FIRMWARE.to_string(),
                    Some(Ok(ver)) => ver.firmware.clone(),
                    _ => format!("USB rev {}", i.firmware),
                };
                format!("Firmware {fw} · USB {} Mb/s", i.speed)
            }
            None => "Camera not connected".into(),
        };
        v.title.set_subtitle(&subtitle);
        v.reconnect_action.set_enabled(!app.updating());
        v.refresh_action.set_enabled(!busy);
        v.refresh.set_tooltip_text(Some(if app.updating() {
            "Not while a firmware update is running"
        } else if busy {
            "Press Reconnect first"
        } else {
            "Read all settings from the camera (F5)"
        }));

        self.draw_preview(app);
        self.draw_alerts(app);

        // Settings.
        for g in &v.camera_groups {
            g.set_sensitive(!busy);
        }
        for c in &v.controls {
            draw_control(c, app);
        }
        for (g, rows) in &v.optional_groups {
            g.set_visible(v.controls.iter().any(|c| rows.contains(&c.i) && c.row.get_visible()));
        }
        v.reset_audio.set_sensitive(app.hid_error.is_none());
        v.mic.set_sensitive(mic.is_some());
        v.mic.set_active(mic == Some(true));
        v.mic.set_subtitle(match mic {
            Some(true) => "Muted: apps recording through the desktop hear silence",
            Some(false) => "System default microphone, live",
            None => "Mute state unknown (is pactl installed?)",
        });
        v.mic_icon.set_icon_name(Some(if mic == Some(true) { "microphone-disabled-symbolic" } else { "audio-input-microphone-symbolic" }));

        self.set_rows(&v.camera_info, camera_rows(app));
        self.set_rows(&v.firmware, firmware_rows(app));
        self.set_rows(&v.startup, startup_rows(app));
        self.draw_confirm(app);
    }

    fn draw_preview(&self, app: &App) {
        let v = &self.view;
        let busy = app.busy();
        let p = &app.preview;
        let running = p.state != State::Stopped;
        v.play.set_icon_name(if running { "media-playback-stop-symbolic" } else { "media-playback-start-symbolic" });
        v.play.set_tooltip_text(Some(if running { "Stop preview" } else { "Start preview" }));
        v.play.set_sensitive(running || (!busy && app.video_path.is_some()));

        // Resolution and frame rate lists.
        let modes: Vec<(u32, u32)> = app.modes.iter().map(|m| (m.width, m.height)).collect();
        if *v.shown_modes.borrow() != modes {
            let names: Vec<String> = modes.iter().map(|(w, h)| format!("{w}×{h}")).collect();
            let names: Vec<&str> = names.iter().map(String::as_str).collect();
            v.resolutions.splice(0, v.resolutions.n_items(), &names);
            *v.shown_modes.borrow_mut() = modes;
        }
        v.resolution.set_selected(app.mode_idx as u32);
        let fps: Vec<u32> = app.modes.get(app.mode_idx).map(|m| m.fps.clone()).unwrap_or_default();
        if *v.shown_fps.borrow() != fps {
            let names: Vec<String> = fps.iter().map(|f| format!("{f} fps")).collect();
            let names: Vec<&str> = names.iter().map(String::as_str).collect();
            v.fps_list.splice(0, v.fps_list.n_items(), &names);
            *v.shown_fps.borrow_mut() = fps.clone();
        }
        v.fps.set_selected(fps.iter().position(|&f| f == app.fps).map_or(gtk::INVALID_LIST_POSITION, |n| n as u32));
        v.resolution.set_sensitive(!busy && !app.modes.is_empty());
        v.fps.set_sensitive(!busy && !app.modes.is_empty());

        if v.generation.get() != p.generation {
            v.generation.set(p.generation);
            v.picture.set_paintable(p.texture.as_ref());
        }
        let ratio = match p.state {
            State::Streaming { width, height } if height > 0 => width as f32 / height as f32,
            _ => app.modes.get(app.mode_idx).filter(|m| m.height > 0).map_or(16.0 / 9.0, |m| m.width as f32 / m.height as f32),
        };
        if (v.aspect.ratio() - ratio).abs() > 1e-4 {
            v.aspect.set_ratio(ratio);
        }
        let live = p.texture.is_some();
        if live {
            v.stack.set_visible_child_name("picture");
            v.frame.add_css_class("live");
        } else {
            v.stack.set_visible_child_name("status");
            v.frame.remove_css_class("live");
        }
        match p.state {
            State::Streaming { width, height } if p.frames > 0 => {
                let s = p.stats;
                v.stats.set_label(&format!("{width}×{height} MJPEG · {:.1} fps · {:.0} KiB/frame · decode {:.1} ms", s.fps, s.jpeg_kib, s.decode_ms));
                v.stats.set_visible(live);
            }
            _ => v.stats.set_visible(false),
        }

        // Why there is no picture. Why the app keeps the preview off comes first: the
        // capture thread's last error (such as its own pause for an update) may be stale.
        let (icon, title, text, spin, button): (&str, &str, String, bool, Option<(&str, StatusAction)>) = match (&p.error, p.state) {
            // The warnings show here too: the settings panel can be hidden in a narrow
            // window.
            (_, State::Stopped) if app.updating() => {
                let mut text = String::from("A firmware update is running. ");
                if app.slow {
                    text.push_str("It is taking longer than expected. Leave the camera plugged in. ");
                }
                text.push_str(&format!("{WHILE_UPDATING} {DONT_SUSPEND}"));
                if app.sleep_unblocked {
                    text.push_str(" The sleep block couldn't be taken: keep the computer awake, on power and with its lid open.");
                }
                ("software-update-available-symbolic", "Preview paused", text, false, None)
            }
            (_, State::Stopped) if app.hold.is_some() => {
                let (title, text) = app.hold.map(Hold::banner).unwrap_or_default();
                ("camera-disabled-symbolic", title, text, false, Some(("Reconnect", StatusAction::Reconnect)))
            }
            (Some(e), _) => ("camera-disabled-symbolic", "No picture", e.clone(), false, Some(("Try Again", StatusAction::StartPreview))),
            (None, State::Starting | State::Streaming { .. }) => ("camera-web-symbolic", "Starting the camera…", String::new(), true, None),
            (None, State::Stopped) if app.video_path.is_none() => (
                "camera-disabled-symbolic",
                "Camera not found",
                "Plug in the camera, then press Reconnect.".into(),
                false,
                Some(("Reconnect", StatusAction::Reconnect)),
            ),
            (None, State::Stopped) => (
                "camera-web-symbolic",
                "Preview stopped",
                "Settings still apply to whatever app uses the camera.".into(),
                false,
                Some(("Start Preview", StatusAction::StartPreview)),
            ),
        };
        v.status.set_icon_name(Some(icon));
        v.status.set_title(title);
        v.status.set_description(Some(&glib::markup_escape_text(&text)));
        v.status_spinner.set_visible(spin);
        v.status_spinner.set_spinning(spin);
        match button {
            Some((label, action)) => {
                v.status_button.set_visible(true);
                v.status_button.set_label(label);
                v.status_action.set(action);
                v.status_button.set_sensitive(match action {
                    StatusAction::StartPreview => !busy,
                    StatusAction::Reconnect => !app.updating(),
                });
            }
            None => v.status_button.set_visible(false),
        }
    }

    fn draw_alerts(&self, app: &App) {
        let v = &self.view;
        match &app.hid_error {
            Some(e) => {
                // The udev rule only helps when access was denied, not when the camera
                // is simply absent (unplugged, or restarting). Only that error carries
                // the hint (camera::Camera::open adds it).
                let hint = if e.contains(UDEV_HINT) { UDEV_HINT } else { "" };
                v.hid_card.show("Camera controls unavailable", first_line(e), hint, true);
                v.hid_card.button.set_sensitive(!app.updating());
            }
            None => v.hid_card.root.set_visible(false),
        }
        let banner = if app.other_update {
            Some((
                "Another program is updating the camera's firmware",
                format!("The preview and the controls are paused until it has finished. {WHILE_UPDATING} {DONT_SUSPEND}"),
                false,
            ))
        } else {
            app.hold.map(Hold::banner).map(|(t, b)| (t, b, true))
        };
        match banner {
            Some((title, text, reconnect)) => {
                v.hold_card.show(title, &text, "", reconnect);
                v.hold_card.button.set_sensitive(!app.updating());
            }
            None => v.hold_card.root.set_visible(false),
        }

        // This app's install: its progress, with the warnings that must stay visible.
        let c = &v.install_card;
        match app.update {
            UpdateUi::Running(progress) => {
                c.root.set_visible(true);
                c.title.set_label(if app.simulate { "Simulated firmware update" } else { "Updating the camera's firmware" });
                let (stage, fraction) = match progress {
                    // The notices never become the stage (see App::drain_worker).
                    Progress::Starting | Progress::SleepNotBlocked => ("Starting the update…", None),
                    Progress::Sending { sent, total } => ("Sending the firmware to the camera", Some(sent as f64 / total.max(1) as f64)),
                    Progress::Verifying => ("The camera is checking the file…", None),
                    Progress::Restarting | Progress::Slow => ("The camera is installing the update and restarting…", None),
                };
                c.stage.set_label(stage);
                c.spinner.set_visible(fraction.is_none());
                c.spinner.set_spinning(fraction.is_none());
                c.progress.set_visible(fraction.is_some());
                if let Some(f) = fraction {
                    c.progress.set_fraction(f);
                    c.progress.set_text(Some(&format!("{:.0} %", f * 100.0)));
                }
                let mut notes = Vec::new();
                if app.slow {
                    // The update keeps everything it holds meanwhile, but promises nothing
                    // about sleep: the lines below say what the user must keep up.
                    notes.push("Taking longer than expected. Leave the camera plugged in.");
                }
                notes.push(WHILE_UPDATING);
                notes.push(DONT_SUSPEND);
                if app.sleep_unblocked {
                    // The lid lock and GNOME's inhibitor may still be held; the sleep lock isn't.
                    notes.push("The sleep block couldn't be taken: keep the computer awake, on power and with its lid open.");
                }
                c.notes.set_label(&notes.join("\n"));
            }
            _ => {
                c.root.set_visible(false);
                c.spinner.set_spinning(false);
            }
        }
        v.alerts.set_visible(v.hid_card.root.get_visible() || v.hold_card.root.get_visible() || c.root.get_visible());
    }

    fn set_rows(self: &Rc<Self>, g: &DynGroup, rows: Vec<RowDesc>) {
        if *g.last.borrow() == rows {
            return;
        }
        for r in g.rows.take() {
            g.group.remove(&r);
        }
        let mut built = Vec::new();
        for d in &rows {
            let r = self.build_row(d);
            g.group.add(&r);
            built.push(r);
        }
        *g.rows.borrow_mut() = built;
        *g.last.borrow_mut() = rows;
    }

    fn build_row(self: &Rc<Self>, d: &RowDesc) -> adw::ActionRow {
        let r = adw::ActionRow::new();
        r.set_use_markup(false);
        r.set_title(&d.title);
        r.set_subtitle(&d.subtitle);
        r.set_subtitle_selectable(true);
        if let Some((icon, class)) = d.icon {
            let img = gtk::Image::from_icon_name(icon);
            if !class.is_empty() {
                img.add_css_class(class);
            }
            r.add_prefix(&img);
        }
        for s in &d.suffix {
            match s {
                Suffix::Text(t, class) => {
                    let l = gtk::Label::builder().label(t).selectable(true).xalign(1.0).build();
                    l.add_css_class(if class.is_empty() { "dim-label" } else { class });
                    r.add_suffix(&l);
                }
                Suffix::Spinner => {
                    let sp = gtk::Spinner::builder().spinning(true).valign(gtk::Align::Center).build();
                    r.add_suffix(&sp);
                }
                Suffix::Button { label, action, sensitive, tooltip, style } => {
                    let b = gtk::Button::builder().label(*label).valign(gtk::Align::Center).sensitive(*sensitive).build();
                    if !style.is_empty() {
                        b.add_css_class(style);
                    }
                    if !tooltip.is_empty() {
                        b.set_tooltip_text(Some(tooltip));
                    }
                    let (ui, a) = (self.clone(), *action);
                    b.connect_clicked(move |_| ui.run(a));
                    r.add_suffix(&b);
                }
            }
        }
        r
    }

    /// The install confirmation: open while the state asks for it.
    fn draw_confirm(self: &Rc<Self>, app: &App) {
        let v = &self.view;
        let Ok(mut slot) = v.confirm.try_borrow_mut() else { return };
        let UpdateUi::Confirm { understood, allow_sleep } = app.update else {
            if let Some(c) = slot.take() {
                c.dialog.force_close();
            }
            return;
        };
        if slot.is_none() {
            let c = self.confirm_dialog(app);
            c.dialog.present(Some(&v.window));
            *slot = Some(c);
        }
        let Some(c) = slot.as_ref() else { return };
        c.understood.set_active(understood);
        c.allow_sleep.set_active(allow_sleep);
        c.allow_sleep.set_visible(app.offer_allow_sleep);
        // Without "go ahead anyway", an install that can't block sleep is refused before
        // anything is sent. Even with the block, systemd before 257 lets the user's own
        // suspend, restart or power off through (see dfu::update_camera): ask for none.
        c.stay.set_label(if allow_sleep {
            "Don't unplug the camera or log out, and don't suspend, restart or power off the computer until the update has finished. If the computer can't be kept from sleeping, keep it awake, on power and with its lid open yourself."
        } else {
            "Don't unplug the camera or log out, and don't suspend, restart or power off the computer until the update has finished. Keep the computer on power."
        });
        let wait = app.install_wait();
        c.wait.set_label(wait.as_deref().unwrap_or_default());
        c.wait.set_visible(wait.is_some());
        c.install.set_sensitive(understood && wait.is_none());
    }

    fn confirm_dialog(self: &Rc<Self>, app: &App) -> Confirm {
        let version = match &app.prepared {
            Some(Ok((pkg, _))) => pkg.version.clone().unwrap_or_default(),
            _ => String::new(),
        };
        let label = |text: &str, classes: &[&str]| {
            let l = gtk::Label::builder().label(text).wrap(true).xalign(0.0).build();
            l.set_wrap_mode(gtk::pango::WrapMode::WordChar);
            for c in classes {
                l.add_css_class(c);
            }
            l
        };
        // A warning line: an icon, then the text.
        let point = |icon: &str, text: &gtk::Label| {
            let b = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            let img = gtk::Image::from_icon_name(icon);
            img.set_valign(gtk::Align::Start);
            img.set_margin_top(2);
            text.set_hexpand(true);
            b.append(&img);
            b.append(text);
            b
        };
        let body = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(14).margin_start(24).margin_end(24).margin_bottom(12).build();
        body.append(&label(&format!("Install {version}?"), &["title-2"]));
        if app.simulate {
            body.append(&label("Simulation: nothing will be sent to the camera.", &["warning", "heading"]));
        }
        body.append(&label(
            "Sending takes about 4 minutes. The camera then checks the file, installs it and restarts by itself (about a minute).",
            &[],
        ));
        let stay = label("", &[]);
        body.append(&point("process-stop-symbolic", &label("Once started it can't be cancelled, and this app can't be closed until it has finished.", &[])));
        body.append(&point("system-shutdown-symbolic", &stay));
        for (icon, line) in [
            (
                "battery-level-10-symbolic",
                "Losing power while the camera writes its flash can permanently break it. If the camera is plugged into a monitor or a dock, plug it straight into the computer first: some cut USB power when the screen sleeps.",
            ),
            // Only apps open now are refused; one opened later isn't held off.
            (
                "camera-web-symbolic",
                "First close other apps that use the camera, its microphone or its speaker (calls, recorders, browser tabs), and don't open any until the update has finished. The preview pauses during the update.",
            ),
            (
                "audio-input-microphone-symbolic",
                "If the camera is your default microphone or speaker, or sound switches to it when headphones disconnect, pick another one first. Don't mute or unmute the sound meanwhile.",
            ),
        ] {
            body.append(&point(icon, &label(line, &[])));
        }
        body.append(&label(
            "This updater is experimental: it has not updated a camera yet.",
            &["dim-label", "caption"],
        ));
        let allow_sleep = gtk::CheckButton::with_label("Go ahead even though the computer can't be kept from sleeping (I'll keep it awake)");
        let understood = gtk::CheckButton::with_label("I understand the risk");
        for b in [&allow_sleep, &understood] {
            if let Some(l) = b.child().and_downcast::<gtk::Label>() {
                l.set_wrap(true);
            }
            body.append(b);
        }
        let wait = label("", &["dim-label", "caption"]);
        body.append(&wait);
        let scroller = gtk::ScrolledWindow::builder().child(&body).hscrollbar_policy(gtk::PolicyType::Never).propagate_natural_height(true).build();

        let cancel = gtk::Button::with_mnemonic("_Cancel");
        let install = gtk::Button::with_mnemonic("_Install Now");
        install.add_css_class("destructive-action");
        let buttons = gtk::Box::builder().spacing(12).homogeneous(true).halign(gtk::Align::Center).margin_top(12).margin_bottom(24).build();
        for b in [&cancel, &install] {
            b.add_css_class("pill");
            b.set_width_request(160);
            buttons.append(b);
        }
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&adw::HeaderBar::new());
        toolbar.set_content(Some(&scroller));
        toolbar.add_bottom_bar(&buttons);
        let dialog = adw::Dialog::builder().title("Firmware Update").content_width(560).child(&toolbar).build();

        let ui = self.clone();
        understood.connect_toggled(move |b| {
            let on = b.is_active();
            ui.act(|app| app.set_confirm(Some(on), None));
        });
        let ui = self.clone();
        allow_sleep.connect_toggled(move |b| {
            let on = b.is_active();
            ui.act(|app| app.set_confirm(None, Some(on)));
        });
        let d = dialog.clone();
        cancel.connect_clicked(move |_| {
            d.close();
        });
        // Starts the install, unless something got in the way since; once it runs, the
        // next sync closes the dialog.
        let ui = self.clone();
        install.connect_clicked(move |_| ui.act(App::start_install));
        // Closed by the user (Cancel, Escape, the close button): back to Idle. Closed
        // by sync (the state no longer asks for it): nothing to do.
        let ui = self.clone();
        dialog.connect_closed(move |_| {
            if ui.view.syncing.get() {
                return;
            }
            if let Ok(mut slot) = ui.view.confirm.try_borrow_mut() {
                slot.take();
            }
            ui.act(App::cancel_install);
        });
        Confirm { dialog, install, understood, allow_sleep, stay, wait }
    }
}

fn draw_control(c: &Control, app: &App) {
    let s = &SETTINGS[c.i];
    let value = &app.values[c.i];
    c.row.set_visible(app.supported(s.name) && (value.is_some() || !c.optional));
    let cur = app.value(s.name);
    let (enabled, why) = match s.name {
        "hdr" => (
            app.preview.is_streaming(),
            "Start the preview first: switching HDR with no stream running froze the camera (seen on firmware V1.0.0.0).",
        ),
        "exposure" => (app.value("exposure-mode") == Some(2), "Only with shutter priority"),
        _ => (true, ""),
    };
    let ok = app.available(s) && cur.is_some() && enabled;
    c.row.set_sensitive(ok);
    let subtitle = match value {
        Some(Err(e)) if app.available(s) => format!("⚠ {}", first_line(e)),
        _ if !enabled => why.to_string(),
        _ => c.subtitle.to_string(),
    };
    c.row.set_subtitle(&subtitle);
    match &c.kind {
        Kind::Combo(r) => {
            let pos = cur.and_then(|v| s.choices.iter().position(|ch| ch.1 == v));
            r.set_selected(pos.map_or(gtk::INVALID_LIST_POSITION, |p| p as u32));
        }
        Kind::Switch(r) => r.set_active(cur == Some(1)),
        Kind::Slider { scale, reset, log, range } => {
            let Some(r) = app.ranges[c.i] else {
                c.row.set_sensitive(false);
                reset.set_sensitive(false);
                return;
            };
            if range.get() != Some(r) {
                range.set(Some(r));
                let (lo, hi) = (to_pos(r.min, *log), to_pos(r.max, *log));
                let step = if *log { (hi - lo) / 100.0 } else { r.step.max(1) as f64 };
                scale.adjustment().configure(lo, lo, hi, step, step * 10.0, 0.0);
            }
            match cur {
                Some(v) => {
                    let v = signed(v, r);
                    let x = to_pos(v, *log);
                    if (scale.value() - x).abs() > 1e-9 {
                        scale.set_value(x);
                    }
                    reset.set_sensitive(ok && v != r.default);
                    reset.set_tooltip_text(Some(&format!("Reset to default ({})", r.default)));
                }
                None => reset.set_sensitive(false),
            }
        }
    }
}

fn camera_rows(app: &App) -> Vec<RowDesc> {
    let Some(info) = &app.info else {
        return vec![
            row("Not connected", "Plug in the camera, then press Reconnect.")
                .icon("camera-disabled-symbolic", "")
                .button("Reconnect", Action::Reconnect, !app.updating(), "", ""),
        ];
    };
    let product = match &app.version {
        Some(Ok(v)) if !v.product.is_empty() => v.product.clone(),
        _ => info.product.clone(),
    };
    let mut rows = vec![row("Model", "").text(product, ""), row("Serial number", "").text(&info.serial, "")];
    rows.push(match &app.version {
        _ if app.simulate => row("Firmware", "Simulated").text(app::SIMULATED_FIRMWARE, "warning"),
        Some(Ok(v)) => row("Firmware", "").text(&v.firmware, ""),
        Some(Err(e)) => row("Firmware", first_line(e)).text("Unknown", "warning"),
        None => row("Firmware", "").text("Reading…", ""),
    });
    if let Some(Ok(v)) = &app.version
        && !v.hardware.is_empty()
    {
        rows.push(row("Hardware", "").text(&v.hardware, ""));
    }
    rows.push(row("USB connection", "").text(format!("{} Mb/s", info.speed), ""));
    rows
}

fn firmware_rows(app: &App) -> Vec<RowDesc> {
    let mut rows = Vec::new();
    let installing = app.installing();
    let check = |r: RowDesc| {
        if app.checking_firmware {
            r.spinner()
        } else {
            let label = if app.latest.is_some() { "Check Again" } else { "Check" };
            r.button(label, Action::CheckFirmware, app.can_check_firmware(), "", "")
        }
    };
    let current = app.current_firmware();
    rows.push(if installing {
        row("Installing an update", "Its progress is shown at the top of the settings panel.")
            .icon("software-update-available-symbolic", "accent")
    } else if app.checking_firmware {
        check(row("Checking for updates…", ""))
    } else {
        check(match (&app.latest, &current) {
            (None, _) => row("Updates", "Asks the vendor's update server. Nothing is sent to the camera."),
            (Some(Ok(r)), Some(cur)) => match firmware::is_newer(&r.version, cur) {
                Some(true) => row("Update available", r.version.clone()).icon("software-update-available-symbolic", "accent"),
                Some(false) => row("Up to date", format!("The latest firmware is {}", r.version)).icon("object-select-symbolic", "success"),
                None => row("Latest firmware", r.version.clone()),
            },
            (Some(Ok(r)), None) => row("Latest firmware", r.version.clone()),
            (Some(Err(e)), _) => row("Update check failed", e.clone()).icon("dialog-error-symbolic", "error"),
        })
    });

    // Download → verify → dry run → (locked) install.
    if !installing
        && let (Some(_), Some(current)) = (app.available_update(), &current)
    {
        match &app.prepared {
            None if app.preparing => rows.push(row("Downloading and checking…", "").spinner()),
            None => rows.push(
                row("Download and verify", "Downloads the package (about 15 MB), checks every checksum and rehearses the update without touching the camera.")
                    .button("Download", Action::Prepare, true, "", "suggested-action"),
            ),
            Some(Err(e)) => rows.push(row("Package check failed", e.clone()).icon("dialog-error-symbolic", "error").button(
                "Try Again",
                Action::RetryPrepare,
                true,
                "",
                "",
            )),
            Some(Ok((pkg, dry))) => {
                let ok = |t: String| row(t, "").icon("object-select-symbolic", "success");
                rows.push(ok(format!("Downloaded {} ({:.1} MB)", pkg.version.as_deref().unwrap_or("package"), pkg.file_len as f64 / 1e6)));
                rows.push(ok(format!("Archive and flash image checksums ({} partitions)", pkg.partitions.len())));
                rows.push(ok(format!("Newer than installed {current}")));
                rows.push(ok(format!("Dry run: {} packets rebuild the file exactly", dry.frames)));
                if matches!(app.update, UpdateUi::Idle | UpdateUi::Confirm { .. }) {
                    let blocked = app.install_blocked();
                    let idle = matches!(app.update, UpdateUi::Idle);
                    rows.push(row("Install the update", blocked.clone().unwrap_or_else(|| "About 5 minutes. Read the warnings first.".into())).button(
                        "Install…",
                        Action::AskInstall,
                        idle && blocked.is_none(),
                        blocked.unwrap_or_default(),
                        "destructive-action",
                    ));
                }
            }
        }
    }

    match &app.update {
        UpdateUi::Finished(Ok(v)) if app.simulate => rows.push(
            row("Simulation finished", format!("The simulated camera came back with {v}."))
                .icon("object-select-symbolic", "success")
                .button("Dismiss", Action::Dismiss, true, "", ""),
        ),
        UpdateUi::Finished(Ok(v)) => rows.push(row(format!("Updated to {v}"), "").icon("object-select-symbolic", "success")),
        UpdateUi::Finished(Err(e)) => {
            let title = match e.kind {
                Failure::Refused | Failure::SleepNotBlocked => "The update didn't start",
                Failure::NeedsReplug => "The update didn't complete",
                Failure::NotApplied => "The update wasn't applied",
                Failure::Uncertain => "The update's result is unknown",
            };
            rows.push(row(title, e.message.clone()).icon("dialog-error-symbolic", "error").button("Dismiss", Action::Dismiss, true, "", ""));
        }
        _ => {}
    }
    rows
}

fn startup_rows(app: &App) -> Vec<RowDesc> {
    let service = row("Background service", "nuroum-c40-daemon re-applies the profile whenever the camera connects");
    let service = match app.daemon_active {
        Some(true) => service.text("Running", "success"),
        Some(false) => service.text("Not running", "warning"),
        None => service.text("…", ""),
    };
    let (state, label) = if app.profile_exists { ("Saved", "Update") } else { ("None saved", "Save") };
    let why = if app.busy() { "Not while the app keeps off the camera" } else { "Save the current settings as the start-up profile" };
    vec![service, row("Profile", state).button(label, Action::SaveProfile, !app.busy(), why, "")]
}

fn about_dialog() -> adw::AboutDialog {
    let repo = env!("CARGO_PKG_REPOSITORY");
    // No comments: without them the website is a row on the dialog's first page.
    let about = adw::AboutDialog::builder()
        .application_name("Nuroum C40")
        .application_icon("camera-web")
        .version(env!("CARGO_PKG_VERSION"))
        .website(repo)
        .issue_url(format!("{repo}/issues"))
        .license_type(gtk::License::MitX11)
        .build();
    about.add_legal_section("Disclaimer", None, gtk::License::Custom, Some("Not affiliated with Nuroum or Nearity USA Inc."));
    about
}

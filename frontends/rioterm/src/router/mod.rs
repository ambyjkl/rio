pub mod routes;
mod window;
use crate::event::EventProxy;
use crate::router::window::{
    configure_window, create_window_builder, DEFAULT_MINIMUM_WINDOW_HEIGHT,
    DEFAULT_MINIMUM_WINDOW_WIDTH,
};
use crate::screen::{Screen, ScreenWindowProperties};
use assistant::Assistant;
use raw_window_handle::{HasDisplayHandle, HasWindowHandle};
use rio_backend::clipboard::Clipboard;
use rio_backend::config::Config as RioConfig;
use rio_backend::error::{RioError, RioErrorLevel, RioErrorType};
pub(crate) use window::{quake_fills_monitor, quake_size};

use rio_backend::event::WindowId;
use rio_window::dpi::{PhysicalPosition, PhysicalSize};
use rio_window::event_loop::ActiveEventLoop;
use rio_window::keyboard::{Key, NamedKey};
#[cfg(not(any(target_os = "macos", windows)))]
use rio_window::platform::startup_notify::{
    self, EventLoopExtStartupNotify, WindowAttributesExtStartupNotify,
};
use rio_window::window::{Fullscreen, Window};
use routes::{assistant, RoutePath};
use rustc_hash::FxHashMap;
use std::time::{Duration, Instant};

// 𜱭𜱭 unicode is not available yet for all OS
// https://www.unicode.org/charts/PDF/Unicode-16.0/U160-1CC00.pdf
// #[cfg(any(target_os = "macos", target_os = "windows"))]
// const RIO_TITLE: &str = "𜱭𜱭";
// #[cfg(not(any(target_os = "macos", target_os = "windows")))]
const RIO_TITLE: &str = "▲";

/// The modal overlays that can own keyboard/IME input, in dispatch
/// priority order (see [`Route::active_modal`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Modal {
    /// The island tab-rename input (a text sink).
    IslandRename,
    /// The command palette (a text sink).
    CommandPalette,
    /// The quit confirmation dialog.
    ConfirmQuit,
    /// The paste confirmation dialog, holding a paste that could run
    /// commands.
    ConfirmPaste,
    /// The error assistant; `report_error` can activate it WITHOUT
    /// leaving `RoutePath::Terminal`.
    Assistant,
    /// A non-terminal route (the welcome / config screens).
    Route,
}

pub struct Route<'a> {
    pub assistant: assistant::Assistant,
    pub path: RoutePath,
    pub window: RouteWindow<'a>,
    /// Set by `quit`; the application polls it in `about_to_wait` and
    /// answers with an event loop exit so `exiting` drops every route
    /// (hanging up each PTY child) before the process exits.
    pub quit_requested: bool,
}

impl Route<'_> {
    /// Create a performer.
    #[inline]
    pub fn new(
        assistant: assistant::Assistant,
        path: RoutePath,
        window: RouteWindow,
    ) -> Route {
        Route {
            assistant,
            path,
            window,
            quit_requested: false,
        }
    }
}

impl Route<'_> {
    #[inline]
    pub fn request_redraw(&mut self) {
        self.window.winit_window.request_redraw();
    }

    /// Mark the active context dirty (UI-only) and request a redraw
    /// at the next vsync. Used by overlay input paths (command palette,
    /// assistant, island rename) where the UI changed but terminal
    /// cells didn't. `set_dirty` passes `Renderer::run`'s per-context
    /// gate; the inner damage match hits
    /// `(None, None) => TerminalDamage::Noop` so rows don't rebuild,
    /// and the overlay itself is drawn unconditionally after the loop.
    #[inline]
    pub fn request_overlay_redraw(&mut self) {
        self.window
            .screen
            .ctx_mut()
            .current_mut()
            .renderable_content
            .pending_update
            .set_dirty();
        self.request_redraw();
    }

    #[inline]
    pub fn begin_render(&mut self) {
        self.window.render_timestamp = Instant::now();
    }

    #[inline]
    pub fn update_config(
        &mut self,
        config: &RioConfig,
        db: &rio_backend::sugarloaf::font::FontLibrary,
        should_update_font: bool,
    ) {
        self.window
            .screen
            .update_config(config, db, should_update_font);
    }

    #[inline]
    #[allow(unused_variables)]
    pub fn set_window_subtitle(&mut self, subtitle: &str) {
        #[cfg(target_os = "macos")]
        self.window.winit_window.set_subtitle(subtitle);
    }

    /// Set the native window title, deduplicating against the last
    /// value: every upstream producer may poke redundantly (the whole
    /// design converges instead of change-detecting), so the OS call
    /// happens only when the text really changed.
    #[inline]
    pub fn set_window_title(&mut self, title: &str) {
        if self.window.last_window_title == title {
            return;
        }
        self.window.last_window_title = title.to_string();
        self.window.winit_window.set_title(title);
    }

    /// Refresh the native titlebar from the displayed pane, through the
    /// same fallback chain the tab strip renders.
    #[inline]
    pub fn sync_window_title(&mut self) {
        let title = self
            .window
            .screen
            .context_manager
            .displayed_title_for_current_tab();
        self.set_window_title(&title);
    }

    #[inline]
    pub fn report_error(&mut self, error: &RioError) {
        if error.report == RioErrorType::ConfigurationNotFound {
            self.path = RoutePath::Welcome;
            return;
        }

        self.assistant.set(error.to_owned());
        self.window
            .screen
            .renderer
            .assistant
            .set_error(error.to_owned());
    }

    #[inline]
    pub fn clear_errors(&mut self) {
        self.assistant.clear();
        self.window.screen.renderer.assistant.clear();
        self.path = RoutePath::Terminal;
    }

    #[inline]
    pub fn confirm_quit(&mut self) {
        self.window.screen.renderer.confirm_quit.set_active(true);
        self.request_overlay_redraw();
    }

    /// The modal overlay currently owning keyboard/IME input, in
    /// dispatch priority order. THE roster for KEYBOARD AND IME
    /// dispatch: `has_key_wait`, `modal_owns_input`, and
    /// `overlay_commit_text` all derive from this, so a new overlay
    /// added here is key/IME-gated at once. Mouse paths (hint
    /// hover/click, the application.rs pointer handlers) still walk
    /// their own overlay checks and need separate wiring.
    pub fn active_modal(&self) -> Option<Modal> {
        if self
            .window
            .screen
            .renderer
            .island
            .as_ref()
            .is_some_and(|island| island.is_color_picker_open())
        {
            return Some(Modal::IslandRename);
        }
        if self.window.screen.renderer.command_palette.is_enabled() {
            return Some(Modal::CommandPalette);
        }
        if self.window.screen.renderer.confirm_quit.is_active() {
            return Some(Modal::ConfirmQuit);
        }
        if self.window.screen.renderer.confirm_paste.is_active() {
            return Some(Modal::ConfirmPaste);
        }
        // Only hard errors are modal: a warning toast (font not
        // found on live reload, say) renders over a WORKING terminal
        // and must never swallow typing or Ctrl+C.
        if self.window.screen.renderer.assistant.is_error() {
            return Some(Modal::Assistant);
        }
        if self.path != RoutePath::Terminal {
            return Some(Modal::Route);
        }
        None
    }

    /// Route committed IME text (dead keys, CJK) into the overlay that
    /// owns input, when it is a text sink. Composed characters arrive
    /// ONLY as commits, never as key text, so without this the
    /// overlays would be ASCII-only. Returns whether the text was
    /// consumed (an open text sink swallows even rejected text, the
    /// way `has_key_wait` blocks all keys for it).
    pub fn overlay_commit_text(&mut self, text: &str) -> bool {
        match self.active_modal() {
            Some(Modal::IslandRename) => {
                if let Some(ref mut island) = self.window.screen.renderer.island {
                    if island.append_rename_text(text) {
                        self.request_overlay_redraw();
                    }
                }
                true
            }
            Some(Modal::CommandPalette) => {
                if self
                    .window
                    .screen
                    .renderer
                    .command_palette
                    .append_query(text)
                {
                    self.request_overlay_redraw();
                }
                true
            }
            _ => false,
        }
    }

    /// Whether a modal overlay currently owns keyboard input, so IME
    /// composition must not reach the terminal behind it. Derived from
    /// the same roster as `has_key_wait`, so keys and IME are gated
    /// identically (the welcome screen blocks both: its PTY is live
    /// but invisible).
    #[inline]
    pub fn modal_owns_input(&self) -> bool {
        self.active_modal().is_some()
    }

    #[inline]
    pub fn quit(&mut self) {
        // A direct process::exit here would skip every destructor: no
        // Msg::Shutdown, no hangup, and PTY children ignoring the
        // kernel's HUP-on-master-close would be orphaned.
        self.quit_requested = true;
    }

    #[inline]
    pub fn has_key_wait(
        &mut self,
        key_event: &rio_window::event::KeyEvent,
        clipboard: &mut Clipboard,
    ) -> bool {
        use rio_window::event::ElementState;

        // One dispatch on THE modal roster; each arm keeps its
        // existing handling. `active_modal` already checked each
        // overlay's open state.
        let Some(modal) = self.active_modal() else {
            return false;
        };
        match modal {
            Modal::IslandRename => {
                if let Some(ref mut island) = self.window.screen.renderer.island {
                    island.handle_rename_input(
                        key_event,
                        &mut self.window.screen.context_manager,
                    );
                }
                self.request_overlay_redraw();
                true
            }

            Modal::CommandPalette => {
                if key_event.state == ElementState::Pressed {
                    match &key_event.logical_key {
                        Key::Named(NamedKey::Escape) => {
                            self.window
                                .screen
                                .renderer
                                .command_palette
                                .set_enabled(false);
                            self.request_overlay_redraw();
                        }
                        Key::Named(NamedKey::ArrowUp) => {
                            self.window
                                .screen
                                .renderer
                                .command_palette
                                .move_selection_up();
                            self.request_overlay_redraw();
                        }
                        Key::Named(NamedKey::ArrowDown) => {
                            self.window
                                .screen
                                .renderer
                                .command_palette
                                .move_selection_down();
                            self.request_overlay_redraw();
                        }
                        Key::Named(NamedKey::Tab) => {
                            self.window
                                .screen
                                .renderer
                                .command_palette
                                .move_selection_down();
                            self.request_overlay_redraw();
                        }
                        Key::Named(NamedKey::Enter) => {
                            // Snapshot what the palette wants to do FIRST,
                            // before taking a mut-borrow on it, so we can
                            // freely call other `self.window.screen.*`
                            // methods in the match arms without tripping
                            // the borrow checker on nested disjoint borrows.
                            let selected_font = self
                                .window
                                .screen
                                .renderer
                                .command_palette
                                .get_selected_font();
                            let selected_action = self
                                .window
                                .screen
                                .renderer
                                .command_palette
                                .get_selected_action();
                            use crate::renderer::command_palette::PaletteAction;

                            // Fonts-mode Enter: copy the family name to
                            // the system clipboard and close. The copy
                            // icon on each row advertises this.
                            if let Some(font) = selected_font {
                                clipboard.set(
                                    rio_backend::clipboard::ClipboardType::Clipboard,
                                    font,
                                );
                                self.window
                                    .screen
                                    .renderer
                                    .command_palette
                                    .set_enabled(false);
                                self.request_overlay_redraw();
                                return true;
                            }

                            match selected_action {
                                // `ListFonts` stays inside the palette:
                                // swap the palette's contents from the
                                // command list to the registered font
                                // family names and keep it open.
                                Some(PaletteAction::ListFonts) => {
                                    let fonts =
                                        self.window.screen.sugarloaf.font_family_names();
                                    self.window
                                        .screen
                                        .renderer
                                        .command_palette
                                        .enter_fonts_mode(fonts);
                                }
                                // Any other command is a one-shot: close
                                // the palette first, then dispatch.
                                Some(action) => {
                                    self.window
                                        .screen
                                        .renderer
                                        .command_palette
                                        .set_enabled(false);
                                    self.window
                                        .screen
                                        .execute_palette_action(action, clipboard);
                                }
                                // No match at all: Enter just closes.
                                None => {
                                    self.window
                                        .screen
                                        .renderer
                                        .command_palette
                                        .set_enabled(false);
                                }
                            }
                            self.request_overlay_redraw();
                        }
                        Key::Named(NamedKey::Backspace) => {
                            let modifiers = self.window.screen.modifiers.state();
                            if self
                                .window
                                .screen
                                .renderer
                                .command_palette
                                .backspace_query(modifiers)
                            {
                                self.request_overlay_redraw();
                            }
                        }
                        _ => {
                            if let Some(text) = key_event.text.as_ref() {
                                if self
                                    .window
                                    .screen
                                    .renderer
                                    .command_palette
                                    .append_query(text.as_str())
                                {
                                    self.request_overlay_redraw();
                                }
                            }
                        }
                    }
                }
                true // Block all input when command palette is active
            }

            Modal::ConfirmQuit => {
                if key_event.state == rio_window::event::ElementState::Pressed {
                    match &key_event.logical_key {
                        Key::Character(c) if c.as_str() == "n" || c.as_str() == "N" => {
                            self.window.screen.renderer.confirm_quit.set_active(false);
                            self.request_overlay_redraw();
                        }
                        Key::Named(NamedKey::Escape) => {
                            self.window.screen.renderer.confirm_quit.set_active(false);
                            self.request_overlay_redraw();
                        }
                        Key::Character(c) if c.as_str() == "y" || c.as_str() == "Y" => {
                            self.quit();
                            return true;
                        }
                        _ => {}
                    }
                }
                true
            }

            Modal::ConfirmPaste => {
                if key_event.state == rio_window::event::ElementState::Pressed {
                    match &key_event.logical_key {
                        Key::Character(c) if c.as_str() == "y" || c.as_str() == "Y" => {
                            if let Some(text) =
                                self.window.screen.renderer.confirm_paste.take()
                            {
                                self.window.screen.paste(text, true);
                            }
                            self.request_overlay_redraw();
                        }
                        Key::Named(NamedKey::Enter) => {
                            if let Some(text) =
                                self.window.screen.renderer.confirm_paste.take()
                            {
                                self.window.screen.paste(text, true);
                            }
                            self.request_overlay_redraw();
                        }
                        Key::Character(c) if c.as_str() == "n" || c.as_str() == "N" => {
                            self.window.screen.renderer.confirm_paste.cancel();
                            self.request_overlay_redraw();
                        }
                        Key::Named(NamedKey::Escape) => {
                            self.window.screen.renderer.confirm_paste.cancel();
                            self.request_overlay_redraw();
                        }
                        _ => {}
                    }
                }
                true
            }

            // Path-independent, so a `report_error` toast raised at
            // `RoutePath::Terminal` blocks keys symmetrically with the
            // IME gate and Enter can dismiss it (previously only a mouse
            // click could, while plain keys leaked to the shell). Only
            // the press dismisses: acting on the release would let a
            // toast appearing mid-keystroke vanish unseen, and would
            // send the orphaned release to the PTY under kitty's
            // report-event-types mode.
            Modal::Assistant => {
                if key_event.state == ElementState::Pressed
                    && key_event.logical_key == Key::Named(NamedKey::Enter)
                {
                    self.assistant.clear();
                    self.window.screen.renderer.assistant.clear();
                    self.request_overlay_redraw();
                }
                true
            }

            Modal::Route => {
                let is_enter = key_event.state == ElementState::Pressed
                    && key_event.logical_key == Key::Named(NamedKey::Enter);
                if self.path == RoutePath::Welcome && is_enter {
                    rio_backend::config::create_config_file(None);
                    self.path = RoutePath::Terminal;
                }
                // Block everything else: the PTY behind the welcome
                // screen is live, and keys reaching it would execute
                // invisibly once the terminal appears.
                true
            }
        }
    }
}

pub struct Router<'a> {
    pub routes: FxHashMap<WindowId, Route<'a>>,
    propagated_report: Option<RioError>,
    pub font_library: Box<rio_backend::sugarloaf::font::FontLibrary>,
    pub config_route: Option<WindowId>,
    pub quake_window_id: Option<WindowId>,
    pub clipboard: Clipboard,
    current_tab_id: u64,
    /// Maps the id of a window that died with its display connection to
    /// the id of the window that replaced it. PTY threads, the
    /// scheduler and the terminals keep stamping events with the id they
    /// were created with; [`Router::resolve_window_id`] redirects them.
    window_aliases: FxHashMap<WindowId, WindowId>,
}

impl Router<'_> {
    pub fn new<'b>(
        fonts: rio_backend::sugarloaf::font::SugarloafFonts,
        clipboard: Clipboard,
    ) -> Router<'b> {
        let (font_library, fonts_not_found) =
            rio_backend::sugarloaf::font::FontLibrary::new(fonts);

        let mut propagated_report = None;

        if let Some(err) = fonts_not_found {
            propagated_report = Some(RioError {
                report: RioErrorType::FontsNotFound(err.fonts_not_found),
                level: RioErrorLevel::Warning,
            });
        }

        Router {
            routes: FxHashMap::default(),
            propagated_report,
            config_route: None,
            quake_window_id: None,
            font_library: Box::new(font_library),
            clipboard,
            current_tab_id: 0,
            window_aliases: FxHashMap::default(),
        }
    }

    /// The current id of the window an event was addressed to, following
    /// replacements made by [`Router::replace_window_id`].
    #[inline]
    pub fn resolve_window_id(&self, id: WindowId) -> WindowId {
        self.window_aliases.get(&id).copied().unwrap_or(id)
    }

    /// Record that the window `old` was replaced by `new` after a display
    /// handover: re-key the route and everything that refers to it.
    /// Returns `false` if there was no route under `old`.
    pub fn replace_window_id(&mut self, old: WindowId, new: WindowId) -> bool {
        let Some(mut route) = self.routes.remove(&old) else {
            return false;
        };
        route.window.screen.ctx_mut().set_window_id(new);
        self.routes.insert(new, route);

        for target in self.window_aliases.values_mut() {
            if *target == old {
                *target = new;
            }
        }
        self.window_aliases.insert(old, new);

        if self.config_route == Some(old) {
            self.config_route = Some(new);
        }
        if self.quake_window_id == Some(old) {
            self.quake_window_id = Some(new);
        }
        true
    }

    #[inline]
    pub fn propagate_error_to_next_route(&mut self, error: RioError) {
        self.propagated_report = Some(error);
    }

    #[inline]
    /// Full title re-render across every window, used on config reload
    /// (the template may have changed). Panes the walk skips are marked
    /// dirty and re-render when they surface.
    pub fn update_titles(&mut self) {
        for route in self.routes.values_mut() {
            if route.window.screen.refresh_titles() {
                route.request_overlay_redraw();
            }
        }
    }

    #[inline]
    pub fn get_focused_route(&self) -> Option<WindowId> {
        self.routes
            .iter()
            .find_map(|(key, val)| {
                if val.window.winit_window.has_focus() {
                    Some(key)
                } else {
                    None
                }
            })
            .copied()
    }

    pub fn open_config_window(
        &mut self,
        event_loop: &ActiveEventLoop,
        event_proxy: EventProxy,
        config: &RioConfig,
    ) {
        // In case configuration window does exists already
        if let Some(route_id) = self.config_route {
            if let Some(route) = self.routes.get(&route_id) {
                route.window.winit_window.focus_window();
                return;
            }
        }

        let current_config: RioConfig = config.clone();
        let editor = config.editor.clone();
        let mut args = editor.args;
        args.push(
            rio_backend::config::config_file_path()
                .display()
                .to_string(),
        );
        let new_config = RioConfig {
            shell: rio_backend::config::Shell {
                program: editor.program,
                args,
            },
            ..current_config
        };

        let window = RouteWindow::from_target(
            event_loop,
            event_proxy,
            &new_config,
            &self.font_library,
            "Rio Settings",
            None,
            None,
            None,
            false,
            None,
            None,
        );
        let id: WindowId = window.winit_window.id().into();
        let route = Route::new(Assistant::new(), RoutePath::Terminal, window);
        self.routes.insert(id, route);
        self.config_route = Some(id);
    }

    pub fn open_config_split(&mut self, config: &RioConfig) {
        let current_config: RioConfig = config.clone();
        let editor = config.editor.clone();
        let mut args = editor.args;
        args.push(
            rio_backend::config::config_file_path()
                .display()
                .to_string(),
        );
        let new_config = RioConfig {
            shell: rio_backend::config::Shell {
                program: editor.program,
                args,
            },
            ..current_config
        };

        let window_id = match self.get_focused_route() {
            Some(window_id) => window_id,
            None => return,
        };

        let route = match self.routes.get_mut(&window_id) {
            Some(window) => window,
            None => return,
        };

        route.window.screen.split_right_with_config(new_config);
    }

    #[inline]
    pub fn create_window<'a>(
        &'a mut self,
        event_loop: &'a ActiveEventLoop,
        event_proxy: EventProxy,
        config: &'a rio_backend::config::Config,
        open_url: Option<String>,
        app_id: Option<&str>,
        restored: Option<crate::sessions::layout::Window>,
    ) {
        let tab_id = if config.navigation.is_native() {
            let id = self.current_tab_id;
            self.current_tab_id = self.current_tab_id.wrapping_add(1);
            Some(id.to_string())
        } else {
            None
        };

        let window = RouteWindow::from_target(
            event_loop,
            event_proxy,
            config,
            &self.font_library,
            RIO_TITLE,
            tab_id.as_deref(),
            open_url,
            app_id,
            false,
            None,
            restored,
        );
        let id: WindowId = window.winit_window.id().into();

        let mut route = Route {
            window,
            path: RoutePath::Terminal,
            assistant: Assistant::new(),
            quit_requested: false,
        };

        if let Some(err) = &self.propagated_report {
            route.report_error(err);
            self.propagated_report = None;
        }

        self.routes.insert(id, route);
    }

    /// Create the quake dropdown window: borderless, always on top,
    /// anchored to the top of the primary monitor. Created lazily on
    /// the first toggle and reused afterwards.
    pub fn create_quake_window<'a>(
        &'a mut self,
        event_loop: &'a ActiveEventLoop,
        event_proxy: EventProxy,
        config: &'a rio_backend::config::Config,
        monitor: Option<rio_window::monitor::MonitorHandle>,
        restored: Option<crate::sessions::layout::Window>,
    ) {
        let window = RouteWindow::from_target(
            event_loop,
            event_proxy,
            config,
            &self.font_library,
            RIO_TITLE,
            None,
            None,
            None,
            true,
            monitor,
            restored,
        );
        let id: WindowId = window.winit_window.id().into();
        self.routes.insert(
            id,
            Route {
                window,
                path: RoutePath::Terminal,
                assistant: Assistant::new(),
                quit_requested: false,
            },
        );
        self.quake_window_id = Some(id);
    }

    #[cfg(target_os = "macos")]
    #[inline]
    pub fn create_native_tab<'a>(
        &'a mut self,
        event_loop: &'a ActiveEventLoop,
        event_proxy: EventProxy,
        config: &'a rio_backend::config::Config,
        tab_id: Option<&str>,
        open_url: Option<String>,
    ) {
        let window = RouteWindow::from_target(
            event_loop,
            event_proxy,
            config,
            &self.font_library,
            RIO_TITLE,
            tab_id,
            open_url,
            None,
            false,
            None,
            None,
        );
        self.routes.insert(
            window.winit_window.id().into(),
            Route {
                window,
                path: RoutePath::Terminal,
                assistant: Assistant::new(),
                quit_requested: false,
            },
        );
    }
}

pub struct RouteWindow<'a> {
    pub is_focused: bool,
    /// Whether a real Focused event has ever arrived. A window created
    /// in the background starts `is_focused: false` and may never get
    /// a correcting event; render gating must not freeze it before its
    /// first focus.
    pub focus_seen: bool,
    /// Last title pushed to the OS, for `set_window_title` dedup.
    pub last_window_title: String,
    pub is_occluded: bool,
    pub needs_render_after_occlusion: bool,
    #[cfg(target_os = "windows")]
    pub initial_frame_rendered: bool,
    pub render_timestamp: Instant,
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    pub vblank_interval: Duration,
    pub winit_window: Window,
    pub screen: Screen<'a>,
    /// How the native window was created, kept so it can be created
    /// again on a new display connection (Wayland compositor handover).
    spec: WindowSpec,
    /// `Some` while the display connection is lost: `winit_window` is
    /// then a dead, inert handle and the sugarloaf surface is detached,
    /// but the screen (PTYs, tabs, splits, scrollback) is fully alive.
    orphan: Option<OrphanedWindow>,
}

/// Creation parameters of a native window, see [`RouteWindow::spec`].
#[derive(Clone, Debug)]
struct WindowSpec {
    name: String,
    tab_id: Option<String>,
    app_id: Option<String>,
    quake: bool,
}

/// Window state captured when the display connection was lost, used to
/// recreate an equivalent window afterwards.
#[derive(Clone, Debug)]
struct OrphanedWindow {
    title: String,
    inner_size: PhysicalSize<u32>,
    scale: f64,
    maximized: bool,
    fullscreen: bool,
    visible: bool,
}

impl<'a> RouteWindow<'a> {
    /// Whether the native window died with the display connection and
    /// is waiting for [`RouteWindow::restore_window`].
    #[inline]
    pub fn is_orphaned(&self) -> bool {
        self.orphan.is_some()
    }

    /// Whether this is the quake dropdown window.
    #[inline]
    pub fn is_quake(&self) -> bool {
        self.spec.quake
    }

    /// Whether the quake window was visible when the display was lost.
    #[inline]
    pub fn orphan_was_visible(&self) -> bool {
        self.orphan.as_ref().is_some_and(|o| o.visible)
    }

    /// The display connection was lost: remember what the window looked
    /// like, release the render surface bound to it and drop all
    /// transient input state. Everything else (PTYs, terminal state,
    /// tabs, splits, renderer) stays untouched. Idempotent.
    pub fn orphan_window(&mut self) {
        if self.orphan.is_some() {
            return;
        }

        // The window is gone from the compositor's point of view, so
        // its keyboard focus is too; tell the applications that track
        // focus reporting.
        // The pane focus state dedups, so this is a no-op for windows
        // that were not focused.
        self.screen.on_focus_change(false);
        self.is_focused = false;

        let scale = self.screen.sugarloaf.scale_factor() as f64;
        let size = self.screen.sugarloaf.window_size();
        self.orphan = Some(OrphanedWindow {
            title: if self.last_window_title.is_empty() {
                self.spec.name.clone()
            } else {
                self.last_window_title.clone()
            },
            inner_size: PhysicalSize::new(
                (size.width.round() as u32).max(1),
                (size.height.round() as u32).max(1),
            ),
            scale,
            maximized: self.winit_window.is_maximized(),
            fullscreen: self.winit_window.fullscreen().is_some(),
            visible: self.winit_window.is_visible().unwrap_or(true),
        });

        self.screen.sugarloaf.detach_surface();
        self.screen.reset_input_state();
    }

    /// Create a new native window on the (re-established) display
    /// connection, bind the render surface to it and bring the screen
    /// up to date. The old window handle is dropped; it is inert.
    ///
    /// On error the route stays orphaned, so this can be retried.
    pub fn restore_window(
        &mut self,
        event_loop: &ActiveEventLoop,
        config: &RioConfig,
        quake_monitor: Option<&rio_window::monitor::MonitorHandle>,
    ) -> Result<WindowId, String> {
        let Some(orphan) = self.orphan.clone() else {
            return Ok(self.winit_window.id().into());
        };

        let logical: rio_window::dpi::LogicalSize<f64> =
            orphan.inner_size.to_logical(orphan.scale.max(1.0));
        let window = create_native_window(
            event_loop,
            config,
            &self.spec,
            &orphan.title,
            quake_monitor,
            Some(&|builder: rio_window::window::WindowAttributes| {
                // The quake window is re-created with the same role
                // (layer-shell overlay on Wayland) and sized from the
                // monitor; it is re-anchored whenever it is shown.
                if self.spec.quake {
                    return if quake_monitor.is_none() {
                        builder.with_inner_size(logical)
                    } else {
                        builder
                    };
                }
                builder
                    .with_inner_size(logical)
                    .with_maximized(orphan.maximized)
                    .with_fullscreen(
                        orphan.fullscreen.then_some(Fullscreen::Borderless(None)),
                    )
            }),
        )
        .map_err(|err| format!("unable to create window: {err}"))?;

        self.screen.rebind_window(&window)?;

        let id: WindowId = window.id().into();
        // Dropping the old handle is safe, the window is inert.
        self.winit_window = window;
        self.orphan = None;

        // A fresh window starts unfocused and unoccluded; focus and
        // occlusion events from the compositor correct that, like they
        // do for a window created at startup.
        self.is_focused = self.winit_window.has_focus();
        self.focus_seen = false;
        // Re-sync the focus state of the window and its panes (focus
        // reporting): everything was reported unfocused when the display
        // was lost; report focus-in if the new window already has focus.
        self.screen.on_focus_change(self.is_focused);
        self.last_window_title = orphan.title;
        self.is_occluded = false;
        self.needs_render_after_occlusion = false;
        self.render_timestamp = Instant::now();
        self.update_vblank_interval();
        Ok(id)
    }

    /// What the next Rio is to restore the window from.
    #[cfg(target_os = "linux")]
    pub fn saved(&self) -> Option<crate::sessions::layout::Window> {
        let (tabs, active_tab) = self.screen.context_manager.saved_tabs();
        if tabs.is_empty() {
            return None;
        }
        let quake = self.is_quake();
        let window = &self.winit_window;
        let sugarloaf = &self.screen.sugarloaf;
        let scale = sugarloaf.scale_factor() as f64;
        let size = sugarloaf.window_size();
        Some(crate::sessions::layout::Window {
            // The quake window's comes from the configuration.
            size: (!quake)
                .then(|| (size.width as f64 / scale, size.height as f64 / scale)),
            maximized: window.is_maximized(),
            fullscreen: window.fullscreen().is_some(),
            quake,
            hidden: quake && window.is_visible() == Some(false),
            active_tab,
            tabs,
        })
    }

    pub fn configure_window(&mut self, config: &rio_backend::config::Config) {
        configure_window(&self.winit_window, config);
    }

    pub fn wait_until(&self) -> Option<Duration> {
        // If we need to render after occlusion, render immediately
        if self.needs_render_after_occlusion {
            return None;
        }

        // On macOS, CVDisplayLink handles VSync synchronization automatically,
        // so we don't need software-based frame timing calculations
        #[cfg(target_os = "macos")]
        {
            None
        }

        #[cfg(not(target_os = "macos"))]
        {
            let now = Instant::now();
            let elapsed = now.duration_since(self.render_timestamp);
            let vblank = self.vblank_interval;

            // Calculate how many complete frames have elapsed
            let frames_elapsed = elapsed.as_nanos() / vblank.as_nanos();

            // Calculate when the next frame should occur
            let next_frame_time = self.render_timestamp
                + Duration::from_nanos(
                    (frames_elapsed + 1) as u64 * vblank.as_nanos() as u64,
                );

            if next_frame_time > now {
                // Return the time to wait until the next ideal frame time
                Some(next_frame_time.duration_since(now))
            } else {
                // We've missed the target frame time, render immediately
                None
            }
        }
    }

    // TODO: Use it whenever animated cursor is done
    // pub fn request_animation_frame(&mut self) {
    //     if self.config.renderer.strategy.is_event_based() {
    //         // Schedule a render for the next frame time
    //         let route_id = self.window.screen.ctx().current_route();
    //         let timer_id = TimerId::new(Topic::RenderRoute, route_id);
    //         let event = EventPayload::new(
    //             RioEventType::Rio(RioEvent::RenderRoute(route_id)),
    //             self.window.winit_window.id(),
    //         );

    //         // Always schedule at the next vblank interval
    //         self.scheduler.schedule(event, self.window.vblank_interval, false, timer_id);
    //     } else {
    //         // For game loop rendering, the standard redraw is fine
    //         self.request_redraw();
    //     }
    // }

    #[inline]
    pub fn update_vblank_interval(&mut self) {
        // On macOS, CVDisplayLink handles VSync synchronization automatically,
        // so we don't need to calculate vblank intervals
        #[cfg(not(target_os = "macos"))]
        {
            // Always update vblank interval based on monitor refresh rate
            // Get the display refresh rate, default to 60Hz if unavailable
            let refresh_rate_hz = self
                .winit_window
                .current_monitor()
                .and_then(|monitor| monitor.refresh_rate_millihertz())
                .unwrap_or(60_000) as f64
                / 1000.0; // Convert millihertz to Hz

            // Calculate frame time in microseconds (1,000,000 µs / refresh_rate)
            let frame_time_us = (1_000_000.0 / refresh_rate_hz) as u64;
            self.vblank_interval = Duration::from_micros(frame_time_us);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn from_target<'b>(
        event_loop: &'b ActiveEventLoop,
        event_proxy: EventProxy,
        config: &'b RioConfig,
        font_library: &rio_backend::sugarloaf::font::FontLibrary,
        window_name: &str,
        tab_id: Option<&str>,
        open_url: Option<String>,
        app_id: Option<&str>,
        quake: bool,
        quake_monitor: Option<rio_window::monitor::MonitorHandle>,
        restored: Option<crate::sessions::layout::Window>,
    ) -> RouteWindow<'a> {
        let sized =
            !quake && restored.as_ref().is_none_or(|window| window.size.is_none());
        let spec = WindowSpec {
            name: window_name.to_string(),
            tab_id: tab_id.map(str::to_string),
            app_id: app_id.map(str::to_string),
            quake,
        };
        let winit_window = create_native_window(
            event_loop,
            config,
            &spec,
            window_name,
            quake_monitor.as_ref(),
            Some(&|mut builder: rio_window::window::WindowAttributes| {
                let Some(window) = restored.as_ref().filter(|_| !quake) else {
                    return builder;
                };
                if let Some((width, height)) = window.size {
                    let size = rio_window::dpi::LogicalSize::new(width, height);
                    builder = builder.with_inner_size(size);
                }
                let fullscreen =
                    window.fullscreen.then_some(Fullscreen::Borderless(None));
                builder
                    .with_maximized(window.maximized)
                    .with_fullscreen(fullscreen)
            }),
        )
        .unwrap();

        let properties = ScreenWindowProperties {
            size: winit_window.inner_size(),
            scale: winit_window.scale_factor(),
            raw_window_handle: winit_window.window_handle().unwrap().into(),
            raw_display_handle: winit_window.display_handle().unwrap().into(),
            window_id: winit_window.id(),
            restored,
        };

        let mut screen =
            Screen::new(properties, config, event_proxy, font_library, open_url)
                .expect("Screen not created");

        if sized && (config.window.columns.is_some() || config.window.rows.is_some()) {
            let (physical_width, physical_height) = compute_window_size_from_grid(
                config.window.columns,
                config.window.rows,
                &config.panel,
                &screen.ctx().current().dimension,
                winit_window.inner_size(),
            );
            let _ = winit_window.request_inner_size(PhysicalSize {
                width: physical_width,
                height: physical_height,
            });
            if let Some(pos) =
                centered_position(event_loop, physical_width, physical_height)
            {
                winit_window.set_outer_position(pos);
            }
        }

        // Get the display refresh rate and convert to frame interval
        // On macOS, CVDisplayLink handles VSync synchronization automatically,
        // so we don't need to calculate vblank intervals
        #[cfg(target_os = "macos")]
        let monitor_vblank_interval = Duration::from_micros(16667); // Placeholder value, not used

        #[cfg(not(target_os = "macos"))]
        let monitor_vblank_interval = {
            let monitor_refresh_rate_hz = winit_window
                .current_monitor()
                .and_then(|monitor| monitor.refresh_rate_millihertz())
                .unwrap_or(60_000) as f64
                / 1000.0;

            // Convert to microseconds for precise frame timing
            let frame_time_us = (1_000_000.0 / monitor_refresh_rate_hz) as u64;
            Duration::from_micros(frame_time_us)
        };

        // A window can be created without focus (`open -g`, spawned
        // behind another app) and may never receive a Focused(false)
        // correcting a hardcoded `true`; a stale-true default makes
        // focus-gated paths (the bell mark, its clear) treat an
        // invisible window as watched.
        let is_focused = winit_window.has_focus();
        screen.renderer.is_window_focused = is_focused;
        screen.context_manager.set_window_focus(is_focused);

        Self {
            vblank_interval: monitor_vblank_interval,
            render_timestamp: Instant::now(),
            is_focused,
            focus_seen: false,
            last_window_title: String::new(),
            is_occluded: false,
            needs_render_after_occlusion: false,
            #[cfg(target_os = "windows")]
            initial_frame_rendered: false,
            winit_window,
            screen,
            spec,
            orphan: None,
        }
    }
}

type WindowAttributesHook<'h> = Option<
    &'h dyn Fn(
        rio_window::window::WindowAttributes,
    ) -> rio_window::window::WindowAttributes,
>;

/// Build and create the native window described by `spec`, then apply
/// the configuration-driven window settings. `adjust` can tweak the
/// attributes (e.g. restore the pre-handover size) before creation.
///
/// This is the single creation path of every native window, including
/// the quake dropdown (a layer-shell overlay on Wayland), so a window
/// re-created after a display handover gets the very same role.
fn create_native_window(
    event_loop: &ActiveEventLoop,
    config: &RioConfig,
    spec: &WindowSpec,
    title: &str,
    quake_monitor: Option<&rio_window::monitor::MonitorHandle>,
    adjust: WindowAttributesHook,
) -> Result<Window, rio_window::error::OsError> {
    #[allow(unused_mut)]
    let mut window_builder = create_window_builder(
        title,
        config,
        spec.tab_id.as_deref(),
        spec.app_id.as_deref(),
        spec.quake,
    );

    // The quake window starts hidden; the caller anchors it to the
    // monitor under the cursor and shows it (position changes on
    // every toggle, not just at creation).
    if spec.quake {
        // Geometry must be specified before Wayland's initial configure.
        if let Some(monitor) = quake_monitor {
            window_builder = window_builder.with_inner_size(quake_size(
                &config.window,
                monitor.size(),
                monitor.scale_factor(),
            ));
        }
        window_builder = window_builder.with_visible(false);
        #[cfg(all(feature = "wayland", not(any(target_os = "macos", windows))))]
        {
            use rio_window::platform::wayland::ActiveEventLoopExtWayland;
            if event_loop.is_wayland() {
                // Fixed-size hints keep tiling compositors from replacing
                // the configured dropdown dimensions with a tile's size.
                use rio_window::platform::wayland::WindowAttributesExtWayland;
                window_builder = window_builder
                    .with_resizable(false)
                    .with_quake_overlay(true);
                // Fullscreen/min-max workarounds are only for the xdg
                // fallback. Layer-shell overlays cover the requested output
                // directly without belonging to a virtual desktop.
            }
        }
    }

    #[cfg(not(any(target_os = "macos", windows)))]
    if let Some(token) = event_loop.read_token_from_env() {
        tracing::debug!("Activating window with token: {token:?}");
        window_builder = window_builder.with_activation_token(token);

        // Remove the token from the env.
        startup_notify::reset_activation_token_env();
    }

    if let Some(adjust) = adjust {
        window_builder = adjust(window_builder);
    }

    let winit_window = event_loop.create_window(window_builder)?;
    configure_window(&winit_window, config);
    Ok(winit_window)
}

fn centered_position(
    event_loop: &ActiveEventLoop,
    width: u32,
    height: u32,
) -> Option<PhysicalPosition<i32>> {
    let monitor = event_loop.primary_monitor()?;
    let monitor_size = monitor.size();
    let monitor_pos = monitor.position();
    let x = monitor_pos.x + (monitor_size.width as i32 - width as i32) / 2;
    let y = monitor_pos.y + (monitor_size.height as i32 - height as i32) / 2;
    Some(PhysicalPosition::new(x, y))
}

fn compute_window_size_from_grid(
    columns: Option<u16>,
    rows: Option<u16>,
    panel: &rio_backend::config::layout::Panel,
    dim: &crate::layout::ContextDimension,
    window_size: PhysicalSize<u32>,
) -> (u32, u32) {
    let scale = dim.dimension.scale;
    let scale_u32 = scale.round().max(1.0) as u32;

    let physical_width = match columns {
        Some(columns) if columns > 0 => {
            let margin = (dim.margin.left + dim.margin.right) * scale;
            let panel_edge = (panel.padding.left
                + panel.padding.right
                + panel.margin.left
                + panel.margin.right)
                * scale;
            let raw =
                columns as u32 * dim.cell.cell_width + margin as u32 + panel_edge as u32;
            raw.next_multiple_of(scale_u32)
        }
        _ => window_size.width,
    };

    let physical_height = match rows {
        Some(rows) if rows > 0 => {
            let margin = (dim.margin.top + dim.margin.bottom) * scale;
            let panel_edge = (panel.padding.top
                + panel.padding.bottom
                + panel.margin.top
                + panel.margin.bottom)
                * scale;
            let raw =
                rows as u32 * dim.cell.cell_height + margin as u32 + panel_edge as u32;
            raw.next_multiple_of(scale_u32)
        }
        _ => window_size.height,
    };

    let min_w = (DEFAULT_MINIMUM_WINDOW_WIDTH as f32 * scale).ceil() as u32;
    let min_h = (DEFAULT_MINIMUM_WINDOW_HEIGHT as f32 * scale).ceil() as u32;

    (physical_width.max(min_w), physical_height.max(min_h))
}

#[cfg(test)]
mod grid_size_tests {
    use super::*;
    use rio_backend::config::layout::{Margin, Panel};
    use rio_backend::sugarloaf::layout::TextDimensions;

    fn make_dim(
        width: f32,
        height: f32,
        scale: f32,
        margin: Margin,
    ) -> crate::layout::ContextDimension {
        crate::layout::ContextDimension {
            dimension: TextDimensions {
                width,
                height,
                scale,
            },
            // Canonical cell stride matches the dims so router math
            // (`cols * cell_width`) lines up with what the test
            // labels imply.
            cell: rio_backend::sugarloaf::layout::CellMetrics {
                cell_width: width.round().max(1.0) as u32,
                cell_height: height.round().max(1.0) as u32,
                cell_baseline: 0,
                face_width: width as f64,
                face_height: height as f64,
                face_y: 0.0,
            },
            margin,
            ..Default::default()
        }
    }

    fn win(w: u32, h: u32) -> PhysicalSize<u32> {
        PhysicalSize {
            width: w,
            height: h,
        }
    }

    fn panel_zero() -> Panel {
        Panel {
            padding: Margin::all(0.0),
            margin: Margin::all(0.0),
            ..Default::default()
        }
    }

    #[test]
    fn applies_only_columns_override() {
        let dim = make_dim(10.0, 20.0, 2.0, Margin::all(0.0));
        // 80 * 10.0 = 800, next_multiple_of(2) = 800; height stays at window size
        assert_eq!(
            compute_window_size_from_grid(
                Some(80),
                None,
                &panel_zero(),
                &dim,
                win(1000, 600)
            ),
            (800, 600)
        );
    }

    #[test]
    fn applies_only_rows_override() {
        let dim = make_dim(10.0, 20.0, 2.0, Margin::all(0.0));
        // 24 * 20.0 = 480, next_multiple_of(2) = 480; width stays at window size
        assert_eq!(
            compute_window_size_from_grid(
                None,
                Some(24),
                &panel_zero(),
                &dim,
                win(1000, 600)
            ),
            (1000, 480)
        );
    }

    #[test]
    fn applies_both_overrides() {
        let dim = make_dim(10.0, 20.0, 1.0, Margin::all(0.0));
        assert_eq!(
            compute_window_size_from_grid(
                Some(100),
                Some(40),
                &panel_zero(),
                &dim,
                win(500, 300)
            ),
            (1000, 800)
        );
    }

    #[test]
    fn ignores_zero_overrides_and_keeps_window_size() {
        let dim = make_dim(10.0, 20.0, 2.0, Margin::all(0.0));
        assert_eq!(
            compute_window_size_from_grid(
                Some(0),
                Some(0),
                &panel_zero(),
                &dim,
                win(1000, 600)
            ),
            (1000, 600)
        );
    }

    #[test]
    fn rounds_up_on_hidpi() {
        let dim = make_dim(16.41, 33.0, 2.0, Margin::all(0.0));
        // Canonical cell stride: round(16.41) = 16, round(33.0) = 33.
        // 80 * 16 = 1280, next_multiple_of(2) = 1280
        // 24 * 33 = 792,  next_multiple_of(2) = 792
        assert_eq!(
            compute_window_size_from_grid(
                Some(80),
                Some(24),
                &panel_zero(),
                &dim,
                win(1000, 600)
            ),
            (1280, 792)
        );
    }

    #[test]
    fn includes_terminal_and_panel_margins() {
        let panel = Panel {
            padding: Margin::new(3.0, 2.0, 4.0, 1.0),
            margin: Margin::new(7.0, 6.0, 8.0, 5.0),
            ..Default::default()
        };
        let dim = make_dim(10.0, 20.0, 1.0, Margin::new(4.0, 3.0, 5.0, 2.0));
        assert_eq!(
            compute_window_size_from_grid(Some(10), Some(5), &panel, &dim, win(500, 300)),
            (300, 200)
        );
    }

    #[test]
    fn never_goes_under_minimum() {
        let dim = make_dim(1.0, 1.0, 1.0, Margin::all(0.0));
        assert_eq!(
            compute_window_size_from_grid(
                Some(1),
                Some(1),
                &panel_zero(),
                &dim,
                win(50, 50)
            ),
            (300, 200)
        );
    }
}

//! The Wayland window.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use sctk::reexports::client::protocol::wl_display::WlDisplay;
use sctk::reexports::client::protocol::wl_surface::WlSurface;
use sctk::reexports::client::{Proxy, QueueHandle};

use sctk::compositor::{CompositorState, Region, SurfaceData};
use sctk::reexports::protocols::xdg::activation::v1::client::xdg_activation_v1::XdgActivationV1;
use sctk::shell::xdg::window::WindowDecorations;
use sctk::shell::WaylandSurface;

use tracing::warn;

use crate::dpi::{LogicalSize, PhysicalPosition, PhysicalSize, Position, Size};
use crate::error::{ExternalError, NotSupportedError, OsError as RootOsError};
use crate::event::{Ime, WindowEvent};
use crate::event_loop::AsyncRequestSerial;
use crate::platform_impl::{
    Fullscreen, MonitorHandle as PlatformMonitorHandle, OsError, PlatformIcon,
};
use crate::window::{
    Cursor, CursorGrabMode, ImePurpose, ResizeDirection, Theme, UserAttentionType,
    WindowAttributes, WindowButtons, WindowLevel,
};

use super::event_loop::sink::EventSink;
use super::output::MonitorHandle;
use super::state::WinitState;
use super::types::xdg_activation::XdgActivationTokenData;
use super::types::xdg_system_bell::SystemBell;
use super::{ActiveEventLoop, WaylandError, WindowId};

mod shell;
pub(crate) mod state;

use shell::{LayerWindow, ShellWindow};

pub use state::WindowState;

/// The Wayland window.
pub struct Window {
    /// Shared shell role and stable underlying surface.
    window: ShellWindow,

    /// Window id.
    window_id: WindowId,

    /// Restored after unmapping, which resets xdg_toplevel attributes.
    app_id: Option<String>,

    /// The state of the window.
    window_state: Arc<Mutex<WindowState>>,

    /// Compositor to handle WlRegion stuff.
    compositor: Arc<CompositorState>,

    /// The wayland display used solely for raw window handle.
    #[allow(dead_code)]
    display: WlDisplay,

    /// Xdg activation to request user attention.
    xdg_activation: Option<XdgActivationV1>,

    system_bell: Option<Arc<SystemBell>>,

    /// The state of the requested attention from the `xdg_activation`.
    attention_requested: Arc<AtomicBool>,

    /// Handle to the main queue to perform requests.
    queue_handle: QueueHandle<WinitState>,

    /// Window requests to the event loop.
    window_requests: Arc<WindowRequests>,

    /// Observed monitors.
    monitors: Arc<Mutex<Vec<MonitorHandle>>>,

    /// Source to wake-up the event-loop for window requests.
    event_loop_awakener: calloop::ping::Ping,

    /// The event sink to deliver synthetic events.
    window_events_sink: Arc<Mutex<EventSink>>,
}

impl Window {
    pub(crate) fn new(
        event_loop_window_target: &ActiveEventLoop,
        attributes: WindowAttributes,
    ) -> Result<Self, RootOsError> {
        let (connection, wayland_dispatcher) = match (
            event_loop_window_target.connection(),
            event_loop_window_target.wayland_dispatcher(),
        ) {
            (Some(connection), Some(dispatcher)) => (connection, dispatcher),
            _ => {
                return Err(os_error!(OsError::Misc(
                    "the Wayland display connection is lost"
                )))
            }
        };

        let queue_handle = event_loop_window_target.queue_handle.clone();
        let mut state = event_loop_window_target.state.borrow_mut();

        let monitors = state.monitors.clone();

        let surface = state.compositor_state.create_surface(&queue_handle);
        let compositor = state.compositor_state.clone();
        let xdg_activation = state
            .xdg_activation
            .as_ref()
            .map(|activation_state| activation_state.global().clone());
        let system_bell = state.system_bell.clone();
        let display = connection.display();

        let size: Size = attributes
            .inner_size
            .unwrap_or(LogicalSize::new(800., 600.).into());

        // We prefer server side decorations, however to not have decorations we ask for client
        // side decorations instead.
        let default_decorations = if attributes.decorations {
            WindowDecorations::RequestServer
        } else {
            WindowDecorations::RequestClient
        };

        let app_id = attributes.platform_specific.name.map(|name| name.general);
        let window = if attributes.platform_specific.quake_overlay {
            if let Some(layer_shell) = &state.layer_shell {
                ShellWindow::Layer(Arc::new(LayerWindow::new(
                    surface.clone(),
                    layer_shell,
                    app_id.clone().unwrap_or_else(|| "rio-quake".into()),
                    size.to_logical(1.),
                    attributes.active,
                    attributes.visible,
                    &queue_handle,
                )))
            } else {
                warn!("Wayland layer-shell unavailable; falling back to an xdg quake window");
                ShellWindow::Xdg(state.xdg_shell.create_window(
                    surface.clone(),
                    default_decorations,
                    &queue_handle,
                ))
            }
        } else {
            ShellWindow::Xdg(state.xdg_shell.create_window(
                surface.clone(),
                default_decorations,
                &queue_handle,
            ))
        };

        let mut window_state = WindowState::new(
            connection.clone(),
            &event_loop_window_target.queue_handle,
            &state,
            size,
            window.clone(),
            attributes.preferred_theme,
        );

        // Set transparency hint.
        window_state.set_transparent(attributes.transparent);

        // KWin's blur protocol is binary on/off — glass styles don't
        // exist outside macOS, so any non-Off value maps to "blur on".
        window_state.set_blur(attributes.blur.is_enabled());

        // Set the decorations hint.
        window_state.set_decorate(attributes.decorations);

        // Set the app_id.
        if let (Some(window), Some(name)) = (window.xdg(), &app_id) {
            window.set_app_id(name.clone());
        }

        // Set the window title.
        window_state.set_title(attributes.title);

        // Set the min and max sizes. We must set the hints upon creating a window, so
        // we use the default `1.` scaling...
        let min_size = attributes.min_inner_size.map(|size| size.to_logical(1.));
        let max_size = attributes.max_inner_size.map(|size| size.to_logical(1.));
        window_state.set_min_inner_size(min_size);
        window_state.set_max_inner_size(max_size);

        // Non-resizable implies that the min and max sizes are set to the same value.
        window_state.set_resizable(attributes.resizable);

        // Set startup mode.
        if let Some(window) = window.xdg() {
            match attributes.fullscreen.map(Into::into) {
                Some(Fullscreen::Exclusive(_)) => {
                    warn!("`Fullscreen::Exclusive` is ignored on Wayland");
                }
                #[cfg_attr(not(x11_platform), allow(clippy::bind_instead_of_map))]
                Some(Fullscreen::Borderless(monitor)) => {
                    let output = monitor.and_then(|monitor| match monitor {
                        PlatformMonitorHandle::Wayland(monitor) => Some(monitor.proxy),
                        #[cfg(x11_platform)]
                        PlatformMonitorHandle::X(_) => None,
                    });

                    window.set_fullscreen(output.as_ref())
                }
                _ if attributes.maximized => window.set_maximized(),
                _ => (),
            };
        }

        match attributes.cursor {
            Cursor::Icon(icon) => window_state.set_cursor(icon),
            Cursor::Custom(cursor) => window_state.set_custom_cursor(cursor),
        }

        // Activate the window when the token is passed.
        if let (Some(xdg_activation), Some(token)) = (
            xdg_activation.as_ref(),
            attributes.platform_specific.activation_token,
        ) {
            xdg_activation.activate(token._token, &surface);
        }

        // XXX Do initial commit.
        window.commit();

        // Add the window and window requests into the state.
        let window_state = Arc::new(Mutex::new(window_state));
        let window_id = super::make_wid(&surface);
        state
            .windows
            .get_mut()
            .insert(window_id, window_state.clone());

        let window_requests = WindowRequests {
            redraw_requested: AtomicBool::new(true),
            closed: AtomicBool::new(false),
            lost: AtomicBool::new(false),
        };
        let window_requests = Arc::new(window_requests);
        state
            .window_requests
            .get_mut()
            .insert(window_id, window_requests.clone());

        // Setup the event sync to insert `WindowEvents` right from the window.
        let window_events_sink = state.window_events_sink.clone();

        let mut wayland_source = wayland_dispatcher.as_source_mut();
        let event_queue = wayland_source.queue();

        // Do a roundtrip.
        event_queue.roundtrip(&mut state).map_err(|error| {
            os_error!(OsError::WaylandError(Arc::new(WaylandError::Dispatch(
                error
            ))))
        })?;

        // XXX Wait for the initial configure to arrive.
        while !window_state.lock().unwrap().is_configured() {
            if window_state.lock().unwrap().layer_closed {
                state.windows.get_mut().remove(&window_id);
                state.window_requests.get_mut().remove(&window_id);
                state
                    .window_compositor_updates
                    .retain(|update| update.window_id != window_id);
                return Err(os_error!(OsError::Misc(
                    "layer surface closed before initial configure"
                )));
            }
            event_queue.blocking_dispatch(&mut state).map_err(|error| {
                os_error!(OsError::WaylandError(Arc::new(WaylandError::Dispatch(
                    error
                ))))
            })?;
        }

        // No buffer has been attached, so this never maps an initially hidden
        // window. Layer windows still recreate their role on the first show.
        window_state.lock().unwrap().visible = attributes.visible;

        // Wake-up event loop, so it'll send initial redraw requested.
        let event_loop_awakener = event_loop_window_target.event_loop_awakener.clone();
        event_loop_awakener.ping();

        Ok(Self {
            window,
            display,
            monitors,
            window_id,
            app_id,
            compositor,
            window_state,
            queue_handle,
            xdg_activation,
            system_bell,
            attention_requested: Arc::new(AtomicBool::new(false)),
            event_loop_awakener,
            window_requests,
            window_events_sink,
        })
    }
}

impl Window {
    /// Whether the connection this window belongs to got lost, which makes the window inert.
    #[inline]
    fn is_lost(&self) -> bool {
        self.window_requests.lost.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn id(&self) -> WindowId {
        self.window_id
    }

    #[inline]
    pub fn set_title(&self, title: impl ToString) {
        if self.is_lost() {
            return;
        }

        let new_title = title.to_string();
        self.window_state.lock().unwrap().set_title(new_title);
    }

    #[inline]
    pub fn set_visible(&self, visible: bool) {
        // A lost window (including a layer-shell one) must neither remap a
        // role nor commit on the dead display.
        if self.is_lost() {
            return;
        }

        let mut state = self.window_state.lock().unwrap();
        if state.visible == visible && !(visible && state.layer_closed) {
            return;
        }
        state.visible = visible;
        state.frame_callback_reset();
        if visible {
            if self.window.layer().is_some() {
                // Explicit show permits a fresh attempt, including when the
                // desired visibility was already true during disconnection.
                state.layer_recovery_attempted = false;
                let monitors = self.monitors.lock().unwrap();
                if monitors.is_empty() {
                    state.suspend_layer();
                } else {
                    state.remap_layer(&monitors);
                }
            } else if let Some(window) = self.window.xdg() {
                if state.remap_required {
                    state.last_configure = None;
                }
                // Unmapping resets xdg_toplevel metadata and size hints.
                window.set_title(state.title());
                if let Some(app_id) = &self.app_id {
                    window.set_app_id(app_id.clone());
                }
                state.reload_min_max_hints();
                state.remap_required = false;
                state.reload_transparency_hint();
                self.window.commit();
            }
            self.window_requests
                .redraw_requested
                .store(true, Ordering::Relaxed);
        } else {
            self.window.wl_surface().attach(None, 0, 0);
            self.window.commit();
            state.last_configure = None;
            state.layer_configured = false;
            // Destroying the role also releases any exclusive keyboard focus.
            if let Some(layer) = self.window.layer() {
                layer.destroy_role();
            }
            state.remap_required = true;
        }
        self.event_loop_awakener.ping();
    }

    #[inline]
    pub fn is_visible(&self) -> Option<bool> {
        Some(self.window_state.lock().unwrap().visible)
    }

    #[inline]
    pub fn outer_position(&self) -> Result<PhysicalPosition<i32>, NotSupportedError> {
        Err(NotSupportedError::new())
    }

    #[inline]
    pub fn inner_position(&self) -> Result<PhysicalPosition<i32>, NotSupportedError> {
        Err(NotSupportedError::new())
    }

    #[inline]
    pub fn set_outer_position(&self, _: Position) {
        // Not possible on Wayland.
    }

    #[inline]
    pub fn inner_size(&self) -> PhysicalSize<u32> {
        let window_state = self.window_state.lock().unwrap();
        let scale_factor = window_state.scale_factor();
        super::logical_to_physical_rounded(window_state.inner_size(), scale_factor)
    }

    #[inline]
    pub fn request_redraw(&self) {
        if self.is_lost() {
            return;
        }

        // NOTE: try to not wake up the loop when the event was already scheduled and not yet
        // processed by the loop, because if at this point the value was `true` it could only
        // mean that the loop still haven't dispatched the value to the client and will do
        // eventually, resetting it to `false`.
        if self
            .window_requests
            .redraw_requested
            .compare_exchange(false, true, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            self.event_loop_awakener.ping();
        }
    }

    #[inline]
    pub fn pre_present_notify(&self) {
        if self.is_lost() {
            return;
        }

        self.window_state.lock().unwrap().request_frame_callback();
    }

    #[inline]
    pub fn cancel_pre_present_notify(&self) {
        if self.is_lost() {
            return;
        }

        self.window_state.lock().unwrap().cancel_frame_callback();
    }

    #[inline]
    pub fn outer_size(&self) -> PhysicalSize<u32> {
        let window_state = self.window_state.lock().unwrap();
        let scale_factor = window_state.scale_factor();
        super::logical_to_physical_rounded(window_state.outer_size(), scale_factor)
    }

    #[inline]
    pub fn request_inner_size(&self, size: Size) -> Option<PhysicalSize<u32>> {
        if self.is_lost() {
            return None;
        }

        let mut window_state = self.window_state.lock().unwrap();
        let new_size = window_state.request_inner_size(size);
        self.request_redraw();
        Some(new_size)
    }

    /// Set the minimum inner size for the window.
    #[inline]
    pub fn set_min_inner_size(&self, min_size: Option<Size>) {
        if self.is_lost() {
            return;
        }

        let scale_factor = self.scale_factor();
        let min_size = min_size.map(|size| size.to_logical(scale_factor));
        self.window_state
            .lock()
            .unwrap()
            .set_min_inner_size(min_size);
        // NOTE: Requires commit to be applied.
        self.request_redraw();
    }

    /// Set the maximum inner size for the window.
    #[inline]
    pub fn set_max_inner_size(&self, max_size: Option<Size>) {
        if self.is_lost() {
            return;
        }

        let scale_factor = self.scale_factor();
        let max_size = max_size.map(|size| size.to_logical(scale_factor));
        self.window_state
            .lock()
            .unwrap()
            .set_max_inner_size(max_size);
        // NOTE: Requires commit to be applied.
        self.request_redraw();
    }

    #[inline]
    pub fn resize_increments(&self) -> Option<PhysicalSize<u32>> {
        None
    }

    #[inline]
    pub fn set_resize_increments(&self, _increments: Option<Size>) {
        warn!("`set_resize_increments` is not implemented for Wayland");
    }

    #[inline]
    pub fn set_transparent(&self, transparent: bool) {
        if self.is_lost() {
            return;
        }

        self.window_state
            .lock()
            .unwrap()
            .set_transparent(transparent);
    }

    #[inline]
    pub fn has_focus(&self) -> bool {
        if self.is_lost() {
            return false;
        }

        self.window_state.lock().unwrap().has_focus()
    }

    #[inline]
    pub fn is_minimized(&self) -> Option<bool> {
        // XXX clients don't know whether they are minimized or not.
        None
    }

    #[inline]
    pub fn show_window_menu(&self, position: Position) {
        if self.is_lost() {
            return;
        }

        let scale_factor = self.scale_factor();
        let position = position.to_logical(scale_factor);
        self.window_state.lock().unwrap().show_window_menu(position);
    }

    #[inline]
    pub fn drag_resize_window(
        &self,
        direction: ResizeDirection,
    ) -> Result<(), ExternalError> {
        if self.is_lost() {
            return Err(ExternalError::NotSupported(NotSupportedError::new()));
        }

        self.window_state
            .lock()
            .unwrap()
            .drag_resize_window(direction)
    }

    #[inline]
    pub fn set_resizable(&self, resizable: bool) {
        if self.is_lost() {
            return;
        }

        if self.window_state.lock().unwrap().set_resizable(resizable) {
            // NOTE: Requires commit to be applied.
            self.request_redraw();
        }
    }

    #[inline]
    pub fn is_resizable(&self) -> bool {
        self.window_state.lock().unwrap().resizable()
    }

    #[inline]
    pub fn set_enabled_buttons(&self, _buttons: WindowButtons) {
        // TODO(kchibisov) v5 of the xdg_shell allows that.
    }

    #[inline]
    pub fn enabled_buttons(&self) -> WindowButtons {
        // TODO(kchibisov) v5 of the xdg_shell allows that.
        WindowButtons::all()
    }

    #[inline]
    pub fn scale_factor(&self) -> f64 {
        self.window_state.lock().unwrap().scale_factor()
    }

    #[inline]
    pub fn set_blur(&self, blur: crate::window::BlurStyle) {
        if self.is_lost() {
            return;
        }

        self.window_state
            .lock()
            .unwrap()
            .set_blur(blur.is_enabled());
    }

    #[inline]
    pub fn set_decorations(&self, decorate: bool) {
        if self.is_lost() {
            return;
        }

        self.window_state.lock().unwrap().set_decorate(decorate)
    }

    #[inline]
    pub fn is_decorated(&self) -> bool {
        self.window_state.lock().unwrap().is_decorated()
    }

    #[inline]
    pub fn set_window_level(&self, _level: WindowLevel) {}

    #[inline]
    pub(crate) fn set_window_icon(&self, _window_icon: Option<PlatformIcon>) {}

    #[inline]
    pub fn set_minimized(&self, minimized: bool) {
        if self.is_lost() {
            return;
        }

        // You can't unminimize the window on Wayland.
        if !minimized {
            warn!("Unminimizing is ignored on Wayland.");
            return;
        }

        if let Some(window) = self.window.xdg() {
            window.set_minimized();
        }
    }

    #[inline]
    pub fn is_maximized(&self) -> bool {
        self.window_state
            .lock()
            .unwrap()
            .last_configure
            .as_ref()
            .map(|last_configure| last_configure.is_maximized())
            .unwrap_or_default()
    }

    #[inline]
    pub fn set_maximized(&self, maximized: bool) {
        if self.is_lost() {
            return;
        }

        if let Some(window) = self.window.xdg() {
            if maximized {
                window.set_maximized()
            } else {
                window.unset_maximized()
            }
        }
    }

    #[inline]
    pub(crate) fn fullscreen(&self) -> Option<Fullscreen> {
        let is_fullscreen = self
            .window_state
            .lock()
            .unwrap()
            .last_configure
            .as_ref()
            .map(|last_configure| last_configure.is_fullscreen())
            .unwrap_or_default();

        if is_fullscreen {
            let current_monitor =
                self.current_monitor().map(PlatformMonitorHandle::Wayland);
            Some(Fullscreen::Borderless(current_monitor))
        } else {
            None
        }
    }

    #[inline]
    pub(crate) fn set_fullscreen(&self, fullscreen: Option<Fullscreen>) {
        if self.is_lost() {
            return;
        }

        let Some(window) = self.window.xdg() else {
            return;
        };
        match fullscreen {
            Some(Fullscreen::Exclusive(_)) => {
                warn!("`Fullscreen::Exclusive` is ignored on Wayland");
            }
            #[cfg_attr(not(x11_platform), allow(clippy::bind_instead_of_map))]
            Some(Fullscreen::Borderless(monitor)) => {
                let output = monitor.and_then(|monitor| match monitor {
                    PlatformMonitorHandle::Wayland(monitor) => Some(monitor.proxy),
                    #[cfg(x11_platform)]
                    PlatformMonitorHandle::X(_) => None,
                });

                window.set_fullscreen(output.as_ref())
            }
            None => window.unset_fullscreen(),
        }
    }

    #[inline]
    pub fn set_cursor(&self, cursor: Cursor) {
        if self.is_lost() {
            return;
        }

        let window_state = &mut self.window_state.lock().unwrap();

        match cursor {
            Cursor::Icon(icon) => window_state.set_cursor(icon),
            Cursor::Custom(cursor) => window_state.set_custom_cursor(cursor),
        }
    }

    #[inline]
    pub fn set_cursor_visible(&self, visible: bool) {
        if self.is_lost() {
            return;
        }

        self.window_state
            .lock()
            .unwrap()
            .set_cursor_visible(visible);
    }

    pub fn request_wayland_system_bell(&self) -> bool {
        if self.is_lost() {
            return false;
        }

        // A hidden window (e.g. the quake terminal) has no buffer and no
        // layer role, so the compositor has no mapped surface to attach the
        // bell to and drops it. Report failure so the caller falls back to
        // the sound-theme bell.
        if !self.window_state.lock().unwrap().visible {
            return false;
        }
        if let Some(bell) = &self.system_bell {
            if bell.ring(self.surface()) {
                self.event_loop_awakener.ping();
                return true;
            }
        }
        false
    }

    pub fn request_user_attention(&self, request_type: Option<UserAttentionType>) {
        if self.is_lost() {
            return;
        }

        let xdg_activation = match self.xdg_activation.as_ref() {
            Some(xdg_activation) => xdg_activation,
            None => {
                warn!("`request_user_attention` isn't supported");
                return;
            }
        };

        // Urgency is only removed by the compositor and there's no need to raise urgency when it
        // was already raised.
        if request_type.is_none() || self.attention_requested.load(Ordering::Relaxed) {
            return;
        }

        self.attention_requested.store(true, Ordering::Relaxed);
        let surface = self.surface().clone();
        let data = XdgActivationTokenData::Attention((
            surface.clone(),
            Arc::downgrade(&self.attention_requested),
        ));
        let xdg_activation_token =
            xdg_activation.get_activation_token(&self.queue_handle, data);
        xdg_activation_token.set_surface(&surface);
        xdg_activation_token.commit();
    }

    pub fn request_activation_token(
        &self,
    ) -> Result<AsyncRequestSerial, NotSupportedError> {
        if self.is_lost() {
            return Err(NotSupportedError::new());
        }

        let xdg_activation = match self.xdg_activation.as_ref() {
            Some(xdg_activation) => xdg_activation,
            None => return Err(NotSupportedError::new()),
        };

        let serial = AsyncRequestSerial::get();

        let data = XdgActivationTokenData::Obtain((self.window_id, serial));
        let xdg_activation_token =
            xdg_activation.get_activation_token(&self.queue_handle, data);
        xdg_activation_token.set_surface(self.surface());
        xdg_activation_token.commit();

        Ok(serial)
    }

    #[inline]
    pub fn set_cursor_grab(&self, mode: CursorGrabMode) -> Result<(), ExternalError> {
        if self.is_lost() {
            return Err(ExternalError::NotSupported(NotSupportedError::new()));
        }

        self.window_state.lock().unwrap().set_cursor_grab(mode)
    }

    #[inline]
    pub fn set_cursor_position(&self, position: Position) -> Result<(), ExternalError> {
        if self.is_lost() {
            return Err(ExternalError::NotSupported(NotSupportedError::new()));
        }

        let scale_factor = self.scale_factor();
        let position = position.to_logical(scale_factor);
        self.window_state
            .lock()
            .unwrap()
            .set_cursor_position(position)
            // Request redraw on success, since the state is double buffered.
            .map(|_| self.request_redraw())
    }

    #[inline]
    pub fn drag_window(&self) -> Result<(), ExternalError> {
        if self.is_lost() {
            return Err(ExternalError::NotSupported(NotSupportedError::new()));
        }

        self.window_state.lock().unwrap().drag_window()
    }

    #[inline]
    pub fn set_cursor_hittest(&self, hittest: bool) -> Result<(), ExternalError> {
        if self.is_lost() {
            return Err(ExternalError::NotSupported(NotSupportedError::new()));
        }

        let surface = self.window.wl_surface();

        if hittest {
            surface.set_input_region(None);
            Ok(())
        } else {
            let region = Region::new(&*self.compositor).map_err(|_| {
                ExternalError::Os(os_error!(OsError::Misc("failed to set input region.")))
            })?;
            region.add(0, 0, 0, 0);
            surface.set_input_region(Some(region.wl_region()));
            Ok(())
        }
    }

    #[inline]
    pub fn set_ime_cursor_area(&self, position: Position, size: Size) {
        if self.is_lost() {
            return;
        }

        let window_state = self.window_state.lock().unwrap();
        if window_state.ime_allowed() {
            let scale_factor = window_state.scale_factor();
            let position = position.to_logical(scale_factor);
            let size = size.to_logical(scale_factor);
            window_state.set_ime_cursor_area(position, size);
        }
    }

    #[inline]
    pub fn set_ime_allowed(&self, allowed: bool) {
        if self.is_lost() {
            return;
        }

        let mut window_state = self.window_state.lock().unwrap();

        if window_state.ime_allowed() != allowed && window_state.set_ime_allowed(allowed)
        {
            let event =
                WindowEvent::Ime(if allowed { Ime::Enabled } else { Ime::Disabled });
            self.window_events_sink
                .lock()
                .unwrap()
                .push_window_event(event, self.window_id);
            self.event_loop_awakener.ping();
        }
    }

    #[inline]
    pub fn set_ime_purpose(&self, purpose: ImePurpose) {
        if self.is_lost() {
            return;
        }

        self.window_state.lock().unwrap().set_ime_purpose(purpose);
    }

    #[inline]
    pub fn focus_window(&self) {}

    pub fn is_quake_overlay(&self) -> bool {
        self.window.layer().is_some()
    }

    pub fn prepare_quake_overlay(
        &self,
        size: LogicalSize<f64>,
        output: Option<PlatformMonitorHandle>,
    ) {
        if self.is_lost() {
            return;
        }

        let Some(layer) = self.window.layer() else {
            return;
        };
        let mut state = self.window_state.lock().unwrap();
        if state.visible && !state.layer_closed {
            return;
        }
        let output = output.and_then(|output| match output {
            PlatformMonitorHandle::Wayland(output) => Some(output.proxy),
            #[cfg(x11_platform)]
            PlatformMonitorHandle::X(_) => None,
        });
        layer.set_output(output);
        state.request_inner_size(Size::Logical(LogicalSize::new(
            size.width.max(1.),
            size.height.max(1.),
        )));
    }

    pub fn activate_with_token(&self, token: String) {
        if self.is_lost() {
            return;
        }

        if let Some(activation) = &self.xdg_activation {
            activation.activate(token, self.window.wl_surface());
            self.event_loop_awakener.ping();
        }
    }

    #[inline]
    pub fn surface(&self) -> &WlSurface {
        self.window.wl_surface()
    }

    #[inline]
    pub fn current_monitor(&self) -> Option<MonitorHandle> {
        if self.is_lost() {
            return None;
        }

        let data = self.window.wl_surface().data::<SurfaceData>()?;
        // A compositor need not send surface.leave before removing an output.
        // SCTK can therefore retain old proxies across a layer remap.
        let monitors = self.monitors.lock().unwrap();
        data.outputs()
            .find(|output| monitors.iter().any(|monitor| monitor.proxy == *output))
            .map(MonitorHandle::new)
    }

    #[inline]
    pub fn available_monitors(&self) -> Vec<MonitorHandle> {
        if self.is_lost() {
            return Vec::new();
        }

        self.monitors.lock().unwrap().clone()
    }

    #[inline]
    pub fn primary_monitor(&self) -> Option<MonitorHandle> {
        // XXX there's no such concept on Wayland.
        None
    }

    #[inline]
    pub fn raw_window_handle_raw_window_handle(
        &self,
    ) -> Result<raw_window_handle::RawWindowHandle, raw_window_handle::HandleError> {
        if self.is_lost() {
            return Err(raw_window_handle::HandleError::Unavailable);
        }

        Ok(raw_window_handle::WaylandWindowHandle::new({
            let ptr = self.window.wl_surface().id().as_ptr();
            std::ptr::NonNull::new(ptr as *mut _).expect("wl_surface will never be null")
        })
        .into())
    }

    #[inline]
    pub fn raw_display_handle_raw_window_handle(
        &self,
    ) -> Result<raw_window_handle::RawDisplayHandle, raw_window_handle::HandleError> {
        if self.is_lost() {
            return Err(raw_window_handle::HandleError::Unavailable);
        }

        Ok(raw_window_handle::WaylandDisplayHandle::new({
            let ptr = self.display.id().as_ptr();
            std::ptr::NonNull::new(ptr as *mut _).expect("wl_proxy should never be null")
        })
        .into())
    }

    #[inline]
    pub fn set_theme(&self, theme: Option<Theme>) {
        if self.is_lost() {
            return;
        }

        self.window_state.lock().unwrap().set_theme(theme)
    }

    #[inline]
    pub fn theme(&self) -> Option<Theme> {
        self.window_state.lock().unwrap().theme()
    }

    pub fn set_content_protected(&self, _protected: bool) {}

    #[inline]
    pub fn title(&self) -> String {
        self.window_state.lock().unwrap().title().to_owned()
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        self.window_requests.closed.store(true, Ordering::Relaxed);
        self.event_loop_awakener.ping();
    }
}

/// The request from the window to the event loop.
#[derive(Debug)]
pub struct WindowRequests {
    /// The window was closed.
    pub closed: AtomicBool,

    /// Redraw Requested.
    pub redraw_requested: AtomicBool,

    /// The display connection this window belonged to is gone, the window is inert.
    pub lost: AtomicBool,
}

impl WindowRequests {
    pub fn take_closed(&self) -> bool {
        self.closed.swap(false, Ordering::Relaxed)
    }

    pub fn take_redraw_requested(&self) -> bool {
        self.redraw_requested.swap(false, Ordering::Relaxed)
    }
}

impl TryFrom<&str> for Theme {
    type Error = ();

    /// ```
    /// use rio_window::window::Theme;
    ///
    /// assert_eq!("dark".try_into(), Ok(Theme::Dark));
    /// assert_eq!("lIghT".try_into(), Ok(Theme::Light));
    /// ```
    fn try_from(theme: &str) -> Result<Self, Self::Error> {
        if theme.eq_ignore_ascii_case("dark") {
            Ok(Self::Dark)
        } else if theme.eq_ignore_ascii_case("light") {
            Ok(Self::Light)
        } else {
            Err(())
        }
    }
}

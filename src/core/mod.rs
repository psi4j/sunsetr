//! Core application logic and state management.
//!
//! The `Core` struct owns all runtime state and drives the main loop, applying
//! color changes over time and handling wake, clock-jump, reload, test-mode,
//! and shutdown signals.

mod context;
pub mod period;
pub mod runtime_state;
pub mod schedule;
pub mod smoothing;

#[cfg(test)]
mod tests;

use anyhow::Result;
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::Sender,
    },
    time::Duration,
};

use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle,
    protocol::{
        wl_output::{Event as WlOutputEvent, WlOutput},
        wl_registry::{Event as RegistryEvent, WlRegistry},
    },
};
use wayland_protocols::wp::color_management::v1::client::{
    wp_color_management_output_v1::{
        Event as ColorManagementOutputEvent, WpColorManagementOutputV1,
    },
    wp_color_manager_v1::{Event as ColorManagerEvent, WpColorManagerV1},
};

use crate::{
    backend::{ColorTemperatureBackend, HotplugMode},
    common::{constants::LOCATION_CHANGE_FLOOR_KM, utils},
    config::{self, Config},
    core::{
        context::Context,
        period::{Period, StateChange},
        runtime_state::{AdjustRequest, Adjustment, RuntimeState},
        smoothing::{SmoothTransition, TransitionResult},
    },
    geo::geoclue::{Fix, GeoclueMonitor},
    geo::times::GeoTimes,
    io::signals::{SignalMessage, SignalState},
    state::ipc::IpcNotifier,
};

const BOUNDARY_SLEEP_OVERSHOOT: Duration = Duration::from_millis(50);

/// Fallback interval for `poll_hotplug` while the watcher is unavailable. Each
/// poll is a Wayland roundtrip that wakes the compositor as well.
const HOTPLUG_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// State for the hotplug watcher thread. Outputs are bound only to receive
/// `image_description_changed`.
#[derive(Default)]
struct HotplugWatcherState {
    outputs: HashMap<u32, WatchedOutput>,
    color_manager: Option<WpColorManagerV1>,
    changed: bool,
}

struct WatchedOutput {
    output: WlOutput,
    color_output: Option<WpColorManagementOutputV1>,
}

impl HotplugWatcherState {
    fn add_output(&mut self, name: u32, output: WlOutput) {
        self.outputs.insert(
            name,
            WatchedOutput {
                output,
                color_output: None,
            },
        );
        self.changed = true;
    }

    /// Does nothing if `name` is not the registry name of an output.
    fn remove_output(&mut self, name: u32) {
        let Some(watched) = self.outputs.remove(&name) else {
            return;
        };
        if let Some(color_output) = watched.color_output {
            color_output.destroy();
        }
        if watched.output.version() >= 3 {
            watched.output.release();
        }
        self.changed = true;
    }

    fn take_changed(&mut self) -> bool {
        std::mem::take(&mut self.changed)
    }

    /// Create the `wp_color_management_output_v1` of each output that has none.
    /// The compositor can advertise outputs and the color manager in either order.
    fn watch_image_descriptions(&mut self, qh: &QueueHandle<Self>) {
        let Some(manager) = &self.color_manager else {
            return;
        };
        for watched in self.outputs.values_mut() {
            watched
                .color_output
                .get_or_insert_with(|| manager.get_output(&watched.output, qh, ()));
        }
    }
}

/// Ensures a watcher that ends by panic still wakes the main loop before its
/// current sleep expires.
struct WatcherAliveGuard {
    alive: Arc<AtomicBool>,
    sender: Sender<SignalMessage>,
}

impl Drop for WatcherAliveGuard {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::SeqCst);
        let _ = self.sender.send(SignalMessage::HotplugCheck);
    }
}

impl Dispatch<WlRegistry, ()> for HotplugWatcherState {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: RegistryEvent,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            RegistryEvent::Global {
                name,
                interface,
                version,
            } => {
                match interface.as_str() {
                    "wl_output" => {
                        let output = registry.bind(name, version.min(4), qh, ());
                        state.add_output(name, output);
                    }
                    "wp_color_manager_v1" => {
                        state.color_manager = Some(registry.bind(name, 1, qh, ()));
                    }
                    _ => return,
                }
                state.watch_image_descriptions(qh);
            }
            RegistryEvent::GlobalRemove { name } => state.remove_output(name),
            _ => {}
        }
    }
}

impl Dispatch<WlOutput, ()> for HotplugWatcherState {
    fn event(
        _: &mut Self,
        _: &WlOutput,
        _: WlOutputEvent,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpColorManagerV1, ()> for HotplugWatcherState {
    fn event(
        _: &mut Self,
        _: &WpColorManagerV1,
        _: ColorManagerEvent,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpColorManagementOutputV1, ()> for HotplugWatcherState {
    fn event(
        state: &mut Self,
        _: &WpColorManagementOutputV1,
        event: ColorManagementOutputEvent,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ColorManagementOutputEvent::ImageDescriptionChanged = event {
            state.changed = true;
        }
    }
}

pub(crate) struct CoreParams {
    pub backend: Box<dyn ColorTemperatureBackend>,
    pub runtime_state: RuntimeState,
    pub signal_state: SignalState,
    pub debug_enabled: bool,
    pub bypass_smoothing: bool,
    pub ipc_notifier: Option<IpcNotifier>,
    pub geoclue: Option<GeoclueMonitor>,
}

/// State machine that owns the runtime state and drives the main loop.
pub(crate) struct Core {
    backend: Box<dyn ColorTemperatureBackend>,
    signal_state: SignalState,
    debug_enabled: bool,
    bypass_smoothing: bool,
    ipc_notifier: Option<IpcNotifier>,
    geoclue: Option<GeoclueMonitor>,
    runtime_state: RuntimeState,
    previous_runtime_state: Option<RuntimeState>,
}

impl Core {
    pub fn new(params: CoreParams) -> Self {
        Self {
            backend: params.backend,
            signal_state: params.signal_state,
            debug_enabled: params.debug_enabled,
            bypass_smoothing: params.bypass_smoothing,
            ipc_notifier: params.ipc_notifier,
            geoclue: params.geoclue,
            runtime_state: params.runtime_state,
            previous_runtime_state: None,
        }
    }

    /// Recompute the current period, recalculating geo times automatically.
    pub fn update_runtime_state(&mut self) -> StateChange {
        let (new_runtime_state, change) = self.runtime_state.with_current_period();

        if !matches!(change, StateChange::None) {
            self.previous_runtime_state = Some(self.runtime_state.clone());
            self.runtime_state = new_runtime_state;
        } else {
            self.runtime_state = new_runtime_state;
        }

        change
    }

    /// The state for `new_config`. Under GeoClue a config that leaves no geo
    /// schedule takes the thread's last fix, so a preset round trip through a
    /// non-geo config comes back to the live location, else the cached fix
    /// unless the agent is known to be missing. The error leaves the previous
    /// configuration running.
    fn state_for_config(&self, new_config: &Config) -> Result<RuntimeState> {
        let target_state = self.runtime_state.with_config(new_config)?;
        if !new_config.uses_geoclue() || target_state.geo_times().is_some() {
            return Ok(target_state);
        }
        let fix = match self.geoclue.as_ref().and_then(GeoclueMonitor::latest_fix) {
            Some(fix) => fix,
            None if self.agent_missing() => {
                anyhow::bail!("GeoClue has no authorization agent for this session")
            }
            None => crate::state::location::read_cached_fix().ok_or_else(|| {
                anyhow::anyhow!("GeoClue has not reported a location for this session")
            })?,
        };
        target_state
            .with_location(fix)
            .map_err(|e| e.context("Solar calculations failed for the last GeoClue fix"))
    }

    fn agent_missing(&self) -> bool {
        self.agent_present() == Some(false)
    }

    /// The thread's view of the GeoClue authorization agent, `None` while
    /// unknown or without a monitor.
    fn agent_present(&self) -> Option<bool> {
        self.geoclue
            .as_ref()
            .and_then(GeoclueMonitor::agent_present)
    }

    /// Apply a new config, returning `Ok(true)` when the reload moves from a
    /// stable period into a transitioning period. `Reload` messages already
    /// queued are folded in first and the latest config wins, so one change
    /// announced by both the file watcher and SIGUSR2 is applied once.
    pub fn handle_config_reload(&mut self, new_config: Config) -> Result<bool> {
        self.signal_state.interrupt.store(false, Ordering::SeqCst);
        let new_config = self
            .signal_state
            .drain_to_latest_reload()
            .map_or(new_config, |latest| *latest);

        let mut previous_preset = { self.signal_state.current_preset.lock().unwrap().clone() };
        let current_preset = crate::state::preset::get_active_preset().ok().flatten();
        let preset_changed = previous_preset != current_preset;
        let adjustment_cleared = preset_changed && !self.runtime_state.adjustment().is_zero();
        let mut target_state = self.state_for_config(&new_config)?;
        if adjustment_cleared {
            target_state = target_state.with_adjustment(Adjustment::default());
        }
        let values_changed = !self.runtime_state.has_same_effective_values(&target_state);
        let period_changed = self.runtime_state.period() != target_state.period();
        let config_changed = *self.runtime_state.config() != new_config;

        if config_changed && let Some(geoclue) = self.geoclue.as_mut() {
            geoclue.set_active(new_config.uses_geoclue());
        }

        if !values_changed && !period_changed && !preset_changed && !config_changed {
            return Ok(false);
        }

        if adjustment_cleared && let Some(ref ipc_notifier) = self.ipc_notifier {
            ipc_notifier.send_adjustment_changed(&target_state);
        }

        if self.debug_enabled {
            let current_values = self.runtime_state.values();
            let target_values = target_state.values();
            let new_preset = crate::state::preset::get_active_preset().ok().flatten();

            log_pipe!();
            log_debug!("Reload state change detection:");
            log_indented!(
                "State: {:?} → {:?}",
                self.runtime_state.period(),
                target_state.period()
            );
            log_indented!("Temperature: {}K → {}K", current_values.0, target_values.0);
            log_indented!("Gamma: {}% → {}%", current_values.1, target_values.1);

            if previous_preset != new_preset {
                log_indented!("Preset: {:?} → {:?}", previous_preset, new_preset);
            }

            let smoothing_enabled = target_state.config().smoothing;
            if smoothing_enabled {
                log_indented!("Smooth transition: enabled");
            } else {
                log_indented!("Smooth transition: disabled");
            }
        }

        if !self.runtime_state.has_same_effective_values(&target_state) {
            let smoothing_enabled = target_state.config().smoothing;
            let is_wayland_backend = self.backend.backend_name() == "Wayland";

            if smoothing_enabled && is_wayland_backend {
                self.previous_runtime_state = Some(self.runtime_state.clone());
                self.runtime_state = target_state;

                if let Some(ref ipc_notifier) = self.ipc_notifier {
                    if preset_changed {
                        let (target_temp, target_gamma) = self.runtime_state.values();
                        let target_period = self.runtime_state.period();
                        ipc_notifier.send_preset_changed(
                            previous_preset.clone(),
                            current_preset.clone(),
                            target_period,
                            target_temp,
                            target_gamma,
                        );
                    } else if values_changed {
                        let (target_temp, target_gamma) = self.runtime_state.values();
                        let target_period = self.runtime_state.period();
                        ipc_notifier.send_config_changed(target_period, target_temp, target_gamma);
                    }
                }
                if preset_changed {
                    *self.signal_state.current_preset.lock().unwrap() = current_preset.clone();
                    previous_preset = current_preset.clone();
                }

                let mut start_override: Option<(u32, f64)> = None;

                loop {
                    let prev_period = self
                        .previous_runtime_state
                        .as_ref()
                        .map(|s| s.period())
                        .unwrap_or(Period::Day);
                    let mut transition = SmoothTransition::reload(
                        self.previous_runtime_state.as_ref().unwrap(),
                        &self.runtime_state,
                    );
                    transition = transition.silent();

                    if let Some((temp, gamma)) = start_override.take() {
                        transition = transition.with_start_values(temp, gamma);
                    }

                    match transition.execute(
                        self.backend.as_mut(),
                        &self.runtime_state,
                        &self.signal_state.running,
                        Some(&self.signal_state.interrupt),
                    ) {
                        Ok(TransitionResult::Completed) => {
                            let current_period = self.runtime_state.period();

                            if let Some(ref ipc_notifier) = self.ipc_notifier {
                                if prev_period != current_period {
                                    #[cfg(debug_assertions)]
                                    eprintln!(
                                        "DEBUG: Sending PeriodChanged event from config reload: {:?} -> {:?}",
                                        prev_period, current_period
                                    );
                                    ipc_notifier.send_period_changed(prev_period, current_period);
                                }

                                #[cfg(debug_assertions)]
                                eprintln!(
                                    "DEBUG: Sending StateApplied event from config reload ({})",
                                    if current_period.is_static() {
                                        "static period"
                                    } else if current_period.is_stable() {
                                        "stable period"
                                    } else if !prev_period.is_transitioning() {
                                        "entering transition from stable"
                                    } else {
                                        "continuing transition"
                                    }
                                );
                                ipc_notifier
                                    .send_state_applied(&self.runtime_state, self.agent_present());
                            }

                            let entering_transition = !prev_period.is_transitioning()
                                && current_period.is_transitioning();

                            log_pipe!();
                            log_info!("Configuration reloaded and state applied successfully");
                            break Ok(entering_transition);
                        }
                        Ok(TransitionResult::Interrupted {
                            current_temp,
                            current_gamma,
                        }) => {
                            let latest_config = self.signal_state.drain_to_latest_reload();
                            self.signal_state.interrupt.store(false, Ordering::SeqCst);

                            match latest_config {
                                Some(new_config) => {
                                    let mut new_target = self.state_for_config(&new_config)?;
                                    let current_preset =
                                        crate::state::preset::get_active_preset().ok().flatten();
                                    let preset_changed = previous_preset != current_preset;
                                    if preset_changed && !new_target.adjustment().is_zero() {
                                        new_target =
                                            new_target.with_adjustment(Adjustment::default());
                                        if let Some(ref ipc_notifier) = self.ipc_notifier {
                                            ipc_notifier.send_adjustment_changed(&new_target);
                                        }
                                    }
                                    self.previous_runtime_state = Some(self.runtime_state.clone());
                                    self.runtime_state = new_target;
                                    start_override = Some((current_temp, current_gamma));

                                    if let Some(ref ipc_notifier) = self.ipc_notifier {
                                        let (target_temp, target_gamma) =
                                            self.runtime_state.values();
                                        let target_period = self.runtime_state.period();
                                        if preset_changed {
                                            ipc_notifier.send_preset_changed(
                                                previous_preset.clone(),
                                                current_preset.clone(),
                                                target_period,
                                                target_temp,
                                                target_gamma,
                                            );
                                        } else {
                                            ipc_notifier.send_config_changed(
                                                target_period,
                                                target_temp,
                                                target_gamma,
                                            );
                                        }
                                    }
                                    if preset_changed {
                                        *self.signal_state.current_preset.lock().unwrap() =
                                            current_preset.clone();
                                        previous_preset = current_preset;
                                    }

                                    #[cfg(debug_assertions)]
                                    eprintln!(
                                        "DEBUG: Smooth transition interrupted, retrying with newer config (start: {}K/{:.1}%)",
                                        current_temp, current_gamma
                                    );

                                    continue;
                                }
                                None => {
                                    let queued = self.signal_state.drain_adjust_requests();
                                    if !queued.is_empty() {
                                        let adjustment = self.resolve_adjust_requests(queued);
                                        self.runtime_state =
                                            self.runtime_state.with_adjustment(adjustment);
                                        start_override = Some((current_temp, current_gamma));

                                        if let Some(ref ipc_notifier) = self.ipc_notifier {
                                            ipc_notifier
                                                .send_adjustment_changed(&self.runtime_state);
                                        }
                                        continue;
                                    }

                                    #[cfg(debug_assertions)]
                                    eprintln!(
                                        "DEBUG: Smooth transition interrupted by another message, landing on the target"
                                    );
                                    if let Err(e) = self.backend.apply_transition_state(
                                        &self.runtime_state,
                                        &self.signal_state.running,
                                    ) {
                                        log_warning!(
                                            "Failed to apply transition after config reload: {e}"
                                        );
                                        self.restore_previous_runtime_state();
                                        break Err(e);
                                    }

                                    if let Some(ref ipc_notifier) = self.ipc_notifier {
                                        ipc_notifier.send_state_applied(
                                            &self.runtime_state,
                                            self.agent_present(),
                                        );
                                    }

                                    break Ok(!prev_period.is_transitioning()
                                        && self.runtime_state.period().is_transitioning());
                                }
                            }
                        }
                        Err(e) => {
                            log_warning!("Failed to apply transition after config reload: {e}");
                            self.restore_previous_runtime_state();
                            break Err(e);
                        }
                    }
                }
            } else {
                self.previous_runtime_state = Some(self.runtime_state.clone());
                self.runtime_state = target_state;

                match self
                    .backend
                    .apply_startup_state(&self.runtime_state, &self.signal_state.running)
                {
                    Ok(_) => {
                        let prev_period = self
                            .previous_runtime_state
                            .as_ref()
                            .map(|s| s.period())
                            .unwrap_or(Period::Day);
                        let current_period = self.runtime_state.period();

                        if preset_changed {
                            *self.signal_state.current_preset.lock().unwrap() =
                                current_preset.clone();
                        }
                        if let Some(ref ipc_notifier) = self.ipc_notifier {
                            if preset_changed {
                                let (target_temp, target_gamma) = self.runtime_state.values();
                                let target_period = self.runtime_state.period();
                                #[cfg(debug_assertions)]
                                eprintln!(
                                    "DEBUG: Sending PresetChanged event from config reload (non-smooth)"
                                );
                                ipc_notifier.send_preset_changed(
                                    previous_preset.clone(),
                                    current_preset.clone(),
                                    target_period,
                                    target_temp,
                                    target_gamma,
                                );
                            } else if values_changed {
                                let (target_temp, target_gamma) = self.runtime_state.values();
                                let target_period = self.runtime_state.period();
                                #[cfg(debug_assertions)]
                                eprintln!(
                                    "DEBUG: Sending ConfigChanged event from config reload (non-smooth)"
                                );
                                ipc_notifier.send_config_changed(
                                    target_period,
                                    target_temp,
                                    target_gamma,
                                );
                            }

                            if prev_period != current_period {
                                #[cfg(debug_assertions)]
                                eprintln!(
                                    "DEBUG: Sending PeriodChanged event from config reload (non-smooth): {:?} -> {:?}",
                                    prev_period, current_period
                                );
                                ipc_notifier.send_period_changed(prev_period, current_period);
                            }

                            #[cfg(debug_assertions)]
                            eprintln!(
                                "DEBUG: Sending StateApplied event from config reload (non-smooth, {})",
                                if current_period.is_static() {
                                    "static period"
                                } else if current_period.is_stable() {
                                    "stable period"
                                } else if !prev_period.is_transitioning() {
                                    "entering transition from stable"
                                } else {
                                    "continuing transition"
                                }
                            );
                            ipc_notifier
                                .send_state_applied(&self.runtime_state, self.agent_present());
                        }

                        let entering_transition =
                            !prev_period.is_transitioning() && current_period.is_transitioning();

                        log_pipe!();
                        log_info!("Configuration reloaded and state applied successfully");
                        Ok(entering_transition)
                    }
                    Err(e) => {
                        log_warning!("Failed to apply new state after config reload: {e}");
                        self.restore_previous_runtime_state();
                        Err(e)
                    }
                }
            }
        } else {
            let prev_period = self.runtime_state.period();
            self.runtime_state = target_state;
            let current_period = self.runtime_state.period();

            if prev_period != current_period {
                period::log_state_announcement(current_period);
            }

            if preset_changed {
                *self.signal_state.current_preset.lock().unwrap() = current_preset.clone();
            }
            if let Some(ref ipc_notifier) = self.ipc_notifier {
                if preset_changed {
                    let (target_temp, target_gamma) = self.runtime_state.values();
                    let target_period = self.runtime_state.period();
                    ipc_notifier.send_preset_changed(
                        previous_preset.clone(),
                        current_preset.clone(),
                        target_period,
                        target_temp,
                        target_gamma,
                    );
                }

                if prev_period != current_period {
                    #[cfg(debug_assertions)]
                    eprintln!(
                        "DEBUG: Sending PeriodChanged event from config reload (no value change): {:?} -> {:?}",
                        prev_period, current_period
                    );
                    ipc_notifier.send_period_changed(prev_period, current_period);
                }

                #[cfg(debug_assertions)]
                eprintln!(
                    "DEBUG: Sending StateApplied event from config reload (no value change, {})",
                    if current_period.is_static() {
                        "static period"
                    } else if current_period.is_stable() {
                        "stable period"
                    } else if !prev_period.is_transitioning() {
                        "entering transition from stable"
                    } else {
                        "continuing transition"
                    }
                );
                ipc_notifier.send_state_applied(&self.runtime_state, self.agent_present());
            }

            let entering_transition =
                !prev_period.is_transitioning() && current_period.is_transitioning();

            log_pipe!();
            log_info!("Configuration reloaded");
            Ok(entering_transition)
        }
    }

    /// Resolve the requests in order against the adjustment held now, each one
    /// seeing the values the one before it produces.
    fn resolve_adjust_requests(
        &self,
        requests: impl IntoIterator<Item = AdjustRequest>,
    ) -> Adjustment {
        let scheduled = self.runtime_state.scheduled_values();
        requests
            .into_iter()
            .fold(self.runtime_state.adjustment(), |held, request| {
                request.resolve(held, scheduled)
            })
    }

    /// Resolve the request against the adjustment held now, install the
    /// result and apply the values it produces. Further `Adjust` messages
    /// already queued are resolved after it, so a held key settles on its
    /// final adjustment in one transition.
    /// On return the display shows `runtime_state`, even when another message
    /// interrupted the smooth transition.
    fn apply_adjustment(&mut self, request: AdjustRequest) -> Result<()> {
        self.signal_state.interrupt.store(false, Ordering::SeqCst);
        let queued = self.signal_state.drain_adjust_requests();
        let mut adjustment = self.resolve_adjust_requests(std::iter::once(request).chain(queued));

        if adjustment == self.runtime_state.adjustment() {
            return Ok(());
        }

        let smooth =
            self.runtime_state.config().smoothing && self.backend.backend_name() == "Wayland";
        let mut start_override: Option<(u32, f64)> = None;
        self.previous_runtime_state = Some(self.runtime_state.clone());

        loop {
            let target_state = self.runtime_state.with_adjustment(adjustment);
            let values_changed = !self.runtime_state.has_same_effective_values(&target_state);
            self.runtime_state = target_state;

            log_pipe!();
            log_info!("Adjustment: {adjustment}");

            if let Some(ref ipc_notifier) = self.ipc_notifier {
                ipc_notifier.send_adjustment_changed(&self.runtime_state);
            }

            if !values_changed && start_override.is_none() {
                return Ok(());
            }

            if !smooth {
                self.backend
                    .apply_transition_state(&self.runtime_state, &self.signal_state.running)
                    .inspect_err(|_| self.abandon_adjustment())?;
                break;
            }

            let mut transition = SmoothTransition::reload(
                self.previous_runtime_state.as_ref().unwrap(),
                &self.runtime_state,
            )
            .silent()
            .no_announce();
            if let Some((temp, gamma)) = start_override.take() {
                transition = transition.with_start_values(temp, gamma);
            }

            match transition.execute(
                self.backend.as_mut(),
                &self.runtime_state,
                &self.signal_state.running,
                Some(&self.signal_state.interrupt),
            ) {
                Ok(TransitionResult::Completed) => break,
                Ok(TransitionResult::Interrupted {
                    current_temp,
                    current_gamma,
                }) => {
                    self.signal_state.interrupt.store(false, Ordering::SeqCst);
                    let queued = self.signal_state.drain_adjust_requests();
                    if queued.is_empty() {
                        self.backend
                            .apply_transition_state(&self.runtime_state, &self.signal_state.running)
                            .inspect_err(|_| self.abandon_adjustment())?;
                        break;
                    }
                    adjustment = self.resolve_adjust_requests(queued);
                    start_override = Some((current_temp, current_gamma));
                }
                Err(e) => {
                    self.abandon_adjustment();
                    return Err(e);
                }
            }
        }

        if let Some(ref ipc_notifier) = self.ipc_notifier {
            ipc_notifier.send_state_applied(&self.runtime_state, self.agent_present());
        }
        Ok(())
    }

    /// Revert to the state before the failed adjustment and announce the
    /// offset it still holds, since `adjustment_changed` for the abandoned one
    /// has already gone out.
    fn abandon_adjustment(&mut self) {
        self.restore_previous_runtime_state();
        if let Some(ref ipc_notifier) = self.ipc_notifier {
            ipc_notifier.send_adjustment_changed(&self.runtime_state);
        }
    }

    fn restore_previous_runtime_state(&mut self) {
        if let Some(prev_state) = self.previous_runtime_state.take() {
            self.runtime_state = prev_state;
        }
    }

    /// Run the application from initial-state setup through the main loop to
    /// shutdown and cleanup.
    pub fn execute(mut self) -> Result<()> {
        if let Some(custom_dir) = config::get_custom_config_dir() {
            let display_path = utils::private_path(&custom_dir);
            log_block_start!("Base directory: {}", display_path);
        }

        log_block_start!(
            "Successfully connected to {} backend",
            self.backend.backend_name()
        );

        self.apply_initial_state()?;
        self.log_solar_details();

        self.main_loop()?;
        log_block_start!("Shutting down sunsetr...");
        let is_wayland_backend = self.backend.backend_name() == "Wayland";
        let is_instant_shutdown = self.signal_state.instant_shutdown.load(Ordering::SeqCst);

        let smooth_shutdown_performed = if self.runtime_state.config().smoothing
            && is_wayland_backend
            && !is_instant_shutdown
        {
            if let Some(mut transition) = SmoothTransition::shutdown(&self.runtime_state) {
                transition = transition.silent();
                transition
                    .execute(
                        &mut *self.backend,
                        &self.runtime_state,
                        &self.signal_state.running,
                        None,
                    )
                    .is_ok()
            } else {
                false
            }
        } else {
            false
        };

        if !smooth_shutdown_performed && self.backend.backend_name() == "Wayland" {
            if self.debug_enabled {
                log_decorated!("Resetting color temperature and gamma...");
            }
            let running = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
            if let Err(e) = self
                .backend
                .apply_temperature_gamma(6500, 100.0, 0.0, &running)
            {
                log_warning!("Failed to reset color temperature: {e}");
            } else if self.debug_enabled {
                log_decorated!("Gamma reset completed successfully");
            }
        }

        log_decorated!("Performing cleanup...");
        if self.debug_enabled {
            log_decorated!("Starting backend-specific cleanup...");
        }
        self.backend.cleanup(self.debug_enabled);

        Ok(())
    }

    /// Smooth transitions run only on the Wayland backend. Hyprland-based backends
    /// animate via CTM instead, so this applies their state immediately.
    fn apply_initial_state(&mut self) -> Result<()> {
        if !self.signal_state.running.load(Ordering::SeqCst) {
            return Ok(());
        }

        let is_wayland_backend = self.backend.backend_name() == "Wayland";
        let smoothing = self.runtime_state.config().smoothing;
        let startup_duration = self.runtime_state.config().startup_duration;

        let should_transition = smoothing && is_wayland_backend && !self.bypass_smoothing;

        if should_transition && startup_duration >= 0.1 {
            let mut transition = if let Some(ref prev_runtime_state) = self.previous_runtime_state {
                SmoothTransition::reload(prev_runtime_state, &self.runtime_state)
            } else {
                SmoothTransition::startup(&self.runtime_state)
            };

            if crate::time::source::is_simulated() {
                transition = transition.silent();
            }

            let result = transition.execute(
                self.backend.as_mut(),
                &self.runtime_state,
                &self.signal_state.running,
                Some(&self.signal_state.interrupt),
            );
            match result {
                Ok(TransitionResult::Completed) => {}
                Ok(TransitionResult::Interrupted { .. }) => {
                    self.signal_state.interrupt.store(false, Ordering::SeqCst);
                    if let Err(e) = self
                        .backend
                        .apply_transition_state(&self.runtime_state, &self.signal_state.running)
                    {
                        log_warning!("Failed to apply initial state: {e}");
                        log_decorated!("Continuing anyway. Will retry during operation.");
                    }
                }
                Err(e) => {
                    log_warning!("Failed to apply smooth startup transition: {e}");
                    log_decorated!("Falling back to immediate transition...");
                    self.apply_immediate_state(self.runtime_state.period())?;
                }
            }
        } else {
            self.apply_immediate_state(self.runtime_state.period())?;
        }

        if let Some(ref ipc_notifier) = self.ipc_notifier {
            ipc_notifier.send_state_applied(&self.runtime_state, self.agent_present());
        }

        Ok(())
    }

    fn apply_immediate_state(&mut self, _new_period: Period) -> Result<()> {
        match self
            .backend
            .apply_startup_state(&self.runtime_state, &self.signal_state.running)
        {
            Ok(_) => {
                if self.debug_enabled {
                    log_pipe!();
                    log_debug!("Initial state applied successfully");
                }
            }
            Err(e) => {
                log_warning!("Failed to apply initial state: {e}");
                log_decorated!("Continuing anyway. Will retry during operation.");
            }
        }
        Ok(())
    }

    /// Recover state after a wake or clock-jump signal.
    ///
    /// Recomputes the period for the current time, applies new values to the
    /// backend (smoothly when smoothing is enabled and the values changed,
    /// instantly otherwise), updates the Context tracker, and emits IPC
    /// events. Backend errors are logged and the main loop continues on the
    /// next cycle.
    fn recover_state(&mut self, tracker: &mut Context, cause: &str) -> Result<()> {
        self.signal_state.interrupt.store(false, Ordering::SeqCst);

        let prev_snapshot = self.runtime_state.clone();
        // The StateChange return is discarded on purpose. apply_state compares
        // periods itself because StateChange::TransitionProgress is non-None
        // yet only means the period variant is unchanged (still Sunset or still
        // Sunrise), not that a period boundary was crossed.
        let _ = self.update_runtime_state();
        self.apply_state(tracker, &prev_snapshot, cause)
    }

    /// Apply a GeoClue fix and record it in the cache. A fix within
    /// `LOCATION_CHANGE_FLOOR_KM` of a fix this process received changes
    /// nothing, and neither does one arriving after the source switched back
    /// to manual. A cached fix is always replaced, so the display and the
    /// cache show the fix as received.
    fn apply_location(&mut self, tracker: &mut Context, fix: Fix) -> Result<()> {
        if !self.runtime_state.config().uses_geoclue() {
            return Ok(());
        }
        let latitude = crate::geo::cap_latitude(fix.latitude, "GeoClue fix");
        if let Some(times) = self.runtime_state.geo_times()
            && times.fix().is_some_and(|current| !current.cached)
            && times.distance_km(latitude, fix.longitude) < LOCATION_CHANGE_FLOOR_KM
        {
            if self.debug_enabled {
                let (current_latitude, current_longitude) = times.coordinates();
                log_pipe!();
                log_debug!(
                    "GeoClue fix is within {LOCATION_CHANGE_FLOOR_KM} km of {}, keeping it",
                    utils::format_coordinates(current_latitude, current_longitude)
                );
            }
            return Ok(());
        }

        self.signal_state.interrupt.store(false, Ordering::SeqCst);

        let prev_snapshot = self.runtime_state.clone();
        match self.runtime_state.with_location(fix) {
            Ok(state) => self.runtime_state = state,
            Err(e) => {
                log_pipe!();
                log_warning!("Failed to calculate sun times for the new location: {e}");
                log_indented!("Keeping the current location");
                return Ok(());
            }
        }
        self.cache_current_fix();

        log_pipe!();
        log_info!(
            "Location changed to {}, recalculating sun times",
            utils::format_coordinates(latitude, fix.longitude)
        );
        self.log_solar_details();
        self.apply_state(tracker, &prev_snapshot, "location change")
    }

    /// Log a change in the GeoClue agent state. The location in use stays,
    /// since it was correct when GeoClue reported it, and a missing agent
    /// only means no further updates arrive. The display state is sent so
    /// status carries the agent state.
    fn apply_agent_state(&self, present: bool) {
        if !self.runtime_state.config().uses_geoclue() {
            return;
        }
        if !present && let Some(times) = self.runtime_state.geo_times() {
            let (latitude, longitude) = times.coordinates();
            log_pipe!();
            match times.fix() {
                Some(fix) if fix.cached => log_warning!(
                    "Keeping the last GeoClue fix from {} until an agent is running",
                    fix.fixed_at
                        .with_timezone(&chrono::Local)
                        .format("%Y-%m-%d %H:%M")
                ),
                _ => log_warning!(
                    "Keeping the location {} until a GeoClue agent is running",
                    utils::format_coordinates(latitude, longitude)
                ),
            }
        }
        if let Some(ref ipc_notifier) = self.ipc_notifier {
            ipc_notifier.send_state_applied(&self.runtime_state, self.agent_present());
        }
    }

    fn cache_current_fix(&self) {
        if let Some(fix) = self.runtime_state.geo_times().and_then(GeoTimes::fix)
            && let Err(e) = crate::state::location::write_cached_fix(fix)
        {
            log_pipe!();
            log_warning!("Failed to cache the GeoClue fix: {e}");
        }
    }

    fn log_solar_details(&self) {
        if self.debug_enabled
            && let Some(times) = self.runtime_state.geo_times()
        {
            let (latitude, longitude) = times.coordinates();
            let _ = crate::geo::log_solar_debug_info(latitude, longitude);
        }
    }

    /// Apply the current `runtime_state`, smoothing from `prev_snapshot` on
    /// the Wayland backend when the values moved.
    fn apply_state(
        &mut self,
        tracker: &mut Context,
        prev_snapshot: &RuntimeState,
        cause: &str,
    ) -> Result<()> {
        tracker.set_sleeping_to_boundary(false);

        let prev_period = prev_snapshot.period();
        let current_period = self.runtime_state.period();
        let period_changed = prev_period != current_period;

        let smoothing_enabled = self.runtime_state.config().smoothing;
        let is_wayland_backend = self.backend.backend_name() == "Wayland";
        let values_changed = prev_snapshot.values() != self.runtime_state.values();

        let apply_result = if smoothing_enabled
            && is_wayland_backend
            && !self.bypass_smoothing
            && values_changed
        {
            let mut transition = SmoothTransition::reload(prev_snapshot, &self.runtime_state)
                .silent()
                .no_announce();
            let result = transition.execute(
                self.backend.as_mut(),
                &self.runtime_state,
                &self.signal_state.running,
                Some(&self.signal_state.interrupt),
            );
            match result {
                Ok(TransitionResult::Completed) => Ok(()),
                Ok(TransitionResult::Interrupted { .. }) => {
                    self.signal_state.interrupt.store(false, Ordering::SeqCst);
                    self.backend
                        .apply_transition_state(&self.runtime_state, &self.signal_state.running)
                }
                Err(e) => Err(e),
            }
        } else {
            self.backend
                .apply_transition_state(&self.runtime_state, &self.signal_state.running)
        };

        match apply_result {
            Ok(_) => {
                tracker.record_state_update();
                tracker.record_current_period(current_period);

                if let Some(ref ipc_notifier) = self.ipc_notifier {
                    if period_changed {
                        #[cfg(debug_assertions)]
                        eprintln!(
                            "DEBUG: Sending PeriodChanged event from {}: {:?} -> {:?}",
                            cause, prev_period, current_period
                        );
                        ipc_notifier.send_period_changed(prev_period, current_period);
                    }

                    #[cfg(debug_assertions)]
                    eprintln!("DEBUG: Sending StateApplied event from {}", cause);
                    ipc_notifier.send_state_applied(&self.runtime_state, self.agent_present());
                }
            }
            Err(e) => {
                log_pipe!();
                log_error!("Failed to re-apply state after {cause}: {e}");
                log_indented!("Will retry on next cycle...");
            }
        }

        let _ = self.backend.poll_hotplug();

        self.signal_state.interrupt.store(false, Ordering::SeqCst);

        Ok(())
    }

    /// Apply a config received via the `Reload` signal message.
    ///
    /// Delegates to `handle_config_reload`, then updates the Context tracker
    /// according to whether the reload entered a transitioning period, is already
    /// within one, or landed in a stable period. Backend errors are logged and the
    /// main loop continues on the next cycle.
    fn apply_reload(&mut self, tracker: &mut Context, config: crate::config::Config) -> Result<()> {
        match self.handle_config_reload(config) {
            Ok(entering_transition) => {
                if entering_transition {
                    tracker.record_state_update();
                    if let Some(progress) = self.runtime_state.progress() {
                        let percentage_str = utils::format_progress_percentage(
                            progress,
                            tracker.previous_progress(),
                        );
                        let update_interval_secs =
                            self.runtime_state.effective_update_interval_secs();
                        log_block_start!(
                            "Transition {} complete. Next update in {} seconds{}",
                            percentage_str,
                            update_interval_secs,
                            if matches!(
                                self.runtime_state.config().update_interval,
                                crate::config::UpdateInterval::Adaptive
                            ) {
                                " (auto)"
                            } else {
                                ""
                            }
                        );
                        tracker.update_progress(Some(progress));
                        tracker.set_first_transition_logged(true);
                    }
                } else if self.runtime_state.period().is_transitioning() {
                    tracker.record_state_update();
                } else {
                    tracker.record_config_reload();
                }

                #[cfg(debug_assertions)]
                eprintln!(
                    "DEBUG: Config reload complete, entering_transition={}",
                    entering_transition
                );
            }
            Err(e) => {
                log_pipe!();
                log_error!("Failed to apply config changes: {e}");
                log_indented!("Continuing with previous configuration");
            }
        }

        Ok(())
    }

    /// `connection` must belong to this thread alone. Backend `poll_hotplug`
    /// implementations call `EventQueue::roundtrip`, which blocks until its
    /// `wl_display.sync` callback arrives, and a second reader on the same
    /// connection can consume that callback and strand the roundtrip. The
    /// thread is never joined.
    fn hotplug_watcher(
        connection: Connection,
        sender: Sender<SignalMessage>,
        alive: Arc<AtomicBool>,
        debug_enabled: bool,
    ) {
        let alive_guard = WatcherAliveGuard { alive, sender };

        let result = Self::watch_registry(connection, &alive_guard.sender);

        if debug_enabled && let Err(e) = result {
            log_pipe!();
            log_debug!("Hotplug watcher connection ended: {e}");
        }
    }

    fn spawn_hotplug_watcher(&self) -> Result<Arc<AtomicBool>> {
        let connection = Connection::connect_to_env()?;
        let sender = self.signal_state.signal_sender.clone();
        let alive = Arc::new(AtomicBool::new(true));
        let watcher_alive = Arc::clone(&alive);
        let debug_enabled = self.debug_enabled;

        std::thread::Builder::new()
            .name("hotplug-watcher".into())
            .spawn(move || Self::hotplug_watcher(connection, sender, alive, debug_enabled))?;

        Ok(watcher_alive)
    }

    /// Returns only when the connection ends or the main loop has gone away.
    fn watch_registry(
        connection: Connection,
        sender: &Sender<SignalMessage>,
    ) -> Result<(), wayland_client::DispatchError> {
        let mut queue = connection.new_event_queue();
        let _registry = connection.display().get_registry(&queue.handle(), ());
        let mut state = HotplugWatcherState::default();

        // The initial roundtrip leaves `changed` set so the main loop's first
        // pass looks for outputs that arrived before the registry was bound.
        queue.roundtrip(&mut state)?;

        loop {
            if state.take_changed() && sender.send(SignalMessage::HotplugCheck).is_err() {
                return Ok(());
            }
            queue.blocking_dispatch(&mut state)?;
        }
    }

    fn main_loop(&mut self) -> Result<()> {
        let mut tracker = Context::new();
        let is_simulated = crate::time::source::is_simulated();

        let poll_secs = HOTPLUG_POLL_INTERVAL.as_secs();
        let wants_watcher =
            self.backend.hotplug_mode() == HotplugMode::WaylandRegistry && !is_simulated;

        let watcher_alive: Option<Arc<AtomicBool>> = if !wants_watcher {
            None
        } else {
            match self.spawn_hotplug_watcher() {
                Ok(alive) => Some(alive),
                Err(e) => {
                    log_pipe!();
                    log_warning!("Hotplug watcher unavailable: {e}");
                    log_indented!("Falling back to polling every {poll_secs}s");
                    None
                }
            }
        };

        let mut warned_watcher_died = false;

        #[cfg(debug_assertions)]
        eprintln!("DEBUG: Entering main loop, PID: {}", std::process::id());

        #[cfg(debug_assertions)]
        let mut debug_loop_count: u64 = 0;

        'main_loop: while self.signal_state.running.load(Ordering::SeqCst)
            && !crate::time::source::simulation_ended()
        {
            #[cfg(debug_assertions)]
            {
                debug_loop_count += 1;
                eprintln!("DEBUG: Main loop iteration {debug_loop_count} starting");
            }

            // CRITICAL: this must run before any time-based re-evaluation to
            // prevent race conditions when we just slept to the end of a
            // transitioning period.
            if tracker.slept_to_transition_boundary() {
                tracker.set_sleeping_to_boundary(false);

                if !self.runtime_state.transition_end_reached() {
                    continue 'main_loop;
                }

                let (new_state, change) = self.runtime_state.with_next_period();

                #[cfg(debug_assertions)]
                eprintln!(
                    "DEBUG [main_loop]: Forced transition: {:?} -> {:?}, change: {:?}",
                    self.runtime_state.period(),
                    new_state.period(),
                    change
                );

                self.runtime_state = new_state;
                if change != crate::core::period::StateChange::None {
                    self.backend
                        .apply_transition_state(&self.runtime_state, &self.signal_state.running)?;
                    tracker.record_state_update();

                    if let Some(ref ipc_notifier) = self.ipc_notifier {
                        let current_period = self.runtime_state.period();

                        if tracker.is_period_change(current_period) {
                            #[cfg(debug_assertions)]
                            eprintln!(
                                "DEBUG [forced_transition]: Sending PeriodChanged event: {:?} -> {:?}",
                                tracker.previous_period().unwrap_or(current_period),
                                current_period
                            );
                            ipc_notifier.send_period_changed(
                                tracker.previous_period().unwrap_or(current_period),
                                current_period,
                            );
                        }

                        #[cfg(debug_assertions)]
                        eprintln!("DEBUG [forced_transition]: Sending StateApplied event");
                        ipc_notifier.send_state_applied(&self.runtime_state, self.agent_present());
                    }
                }

                tracker.record_current_period(self.runtime_state.period());
                tracker.update_progress(self.runtime_state.progress());
                if !self.runtime_state.period().is_transitioning() {
                    tracker.reset_for_stable_period();
                }
                continue 'main_loop;
            }

            let should_update = if tracker.handle_first_iteration() {
                #[cfg(debug_assertions)]
                eprintln!("DEBUG: First iteration, skipping state update check");
                false
            } else if tracker.handle_config_reload_skip() {
                #[cfg(debug_assertions)]
                eprintln!("DEBUG: Config reload handled, skipping redundant state update");
                false
            } else if self.runtime_state.period().is_transitioning() {
                let update_interval_secs = self.runtime_state.effective_update_interval_secs();

                if !tracker.should_update_during_transition(update_interval_secs) {
                    #[cfg(debug_assertions)]
                    eprintln!("DEBUG: Skipping update. Not time yet.");
                    false
                } else {
                    let state_change = self.update_runtime_state();
                    let update_needed = !matches!(state_change, StateChange::None);

                    #[cfg(debug_assertions)]
                    eprintln!(
                        "DEBUG: update_runtime_state result: {state_change:?} (update_needed: {update_needed})"
                    );

                    update_needed
                }
            } else {
                let state_change = self.update_runtime_state();
                let update_needed = !matches!(state_change, StateChange::None);

                #[cfg(debug_assertions)]
                eprintln!(
                    "DEBUG: update_runtime_state result: {state_change:?} (update_needed: {update_needed})"
                );

                update_needed
            };

            if should_update && self.signal_state.running.load(Ordering::SeqCst) {
                #[cfg(debug_assertions)]
                eprintln!(
                    "DEBUG: Applying state update: {:?}",
                    self.runtime_state.period()
                );

                match self
                    .backend
                    .apply_transition_state(&self.runtime_state, &self.signal_state.running)
                {
                    Ok(_) => {
                        #[cfg(debug_assertions)]
                        eprintln!("DEBUG: State application successful");

                        tracker.record_state_update();

                        if let Some(ref ipc_notifier) = self.ipc_notifier {
                            let current_period = self.runtime_state.period();

                            if tracker.is_period_change(current_period) {
                                #[cfg(debug_assertions)]
                                eprintln!(
                                    "DEBUG: Sending PeriodChanged event: {:?} -> {:?}",
                                    tracker.previous_period().unwrap_or(current_period),
                                    current_period
                                );
                                ipc_notifier.send_period_changed(
                                    tracker.previous_period().unwrap_or(current_period),
                                    current_period,
                                );
                            }

                            #[cfg(debug_assertions)]
                            eprintln!(
                                "DEBUG: Sending StateApplied event from main loop (state was applied)"
                            );
                            ipc_notifier
                                .send_state_applied(&self.runtime_state, self.agent_present());
                        }
                    }
                    Err(e) => {
                        #[cfg(debug_assertions)]
                        eprintln!("DEBUG: State application failed: {e}");

                        log_pipe!();
                        log_error!("Failed to apply state: {e}");
                        log_decorated!("Will retry on next cycle...");
                    }
                }
            }

            let should_log_progress =
                tracker.should_log_progress(self.runtime_state.period(), should_update);

            if !tracker.has_recorded_updates() && self.runtime_state.period().is_transitioning() {
                tracker.record_state_update();
            }

            let calculated_sleep_duration = Self::determine_sleep_duration(
                &self.runtime_state,
                &mut tracker,
                self.debug_enabled,
                should_log_progress,
            )?;

            use std::sync::mpsc::RecvTimeoutError;

            let watcher_is_alive = || {
                watcher_alive
                    .as_ref()
                    .is_some_and(|alive| alive.load(Ordering::SeqCst))
            };
            let hotplug_watcher_active = watcher_is_alive();

            if watcher_alive.is_some()
                && !hotplug_watcher_active
                && !warned_watcher_died
                && self.signal_state.running.load(Ordering::SeqCst)
            {
                warned_watcher_died = true;
                log_pipe!();
                log_warning!("Hotplug watcher stopped");
                log_indented!("Falling back to polling every {poll_secs}s");
            }

            let poll_interval: Option<Duration> = if hotplug_watcher_active {
                None
            } else {
                match self.backend.hotplug_mode() {
                    HotplugMode::Delegated => None,
                    HotplugMode::WaylandRegistry => Some(HOTPLUG_POLL_INTERVAL),
                }
            };

            // Covers an output that arrived before the watcher bound the
            // registry and any HotplugCheck dropped during test mode or a
            // reload drain.
            if self.backend.hotplug_mode() != HotplugMode::Delegated {
                let _ = self.backend.poll_hotplug();
            }

            // In simulation mode crate::time::source::sleep already applies the time
            // scaling, so we cannot pass the full duration to recv_timeout. Handle the
            // simulated sleep on a separate thread instead.
            let recv_result = if crate::time::source::is_simulated() {
                let sleep_handle = std::thread::spawn({
                    let duration = calculated_sleep_duration;
                    move || {
                        crate::time::source::sleep(duration);
                    }
                });

                loop {
                    let _ = self.backend.poll_hotplug();

                    match self
                        .signal_state
                        .signal_receiver
                        .recv_timeout(Duration::from_millis(10))
                    {
                        Ok(msg) => break Ok(msg),
                        Err(RecvTimeoutError::Timeout) => {
                            if sleep_handle.is_finished() {
                                break Err(RecvTimeoutError::Timeout);
                            }
                        }
                        Err(e) => break Err(e),
                    }
                }
            } else {
                let start = std::time::Instant::now();

                loop {
                    let remaining = calculated_sleep_duration.saturating_sub(start.elapsed());
                    if remaining.is_zero() {
                        break Err(RecvTimeoutError::Timeout);
                    }
                    let chunk = match poll_interval {
                        Some(interval) => remaining.min(interval),
                        None => remaining,
                    };

                    match self.signal_state.signal_receiver.recv_timeout(chunk) {
                        Ok(SignalMessage::HotplugCheck) => {
                            let _ = self.backend.poll_hotplug();

                            // A dying watcher sends one last HotplugCheck. Break
                            // so the poll interval is recomputed now.
                            if hotplug_watcher_active && !watcher_is_alive() {
                                break Err(RecvTimeoutError::Timeout);
                            }
                        }
                        Ok(msg) => break Ok(msg),
                        Err(RecvTimeoutError::Timeout) => {
                            if poll_interval.is_some() {
                                let _ = self.backend.poll_hotplug();
                            }
                        }
                        Err(e) => break Err(e),
                    }
                }
            };

            match recv_result {
                Ok(signal_msg) => match signal_msg {
                    crate::io::signals::SignalMessage::HotplugCheck => {
                        let _ = self.backend.poll_hotplug();
                    }
                    crate::io::signals::SignalMessage::ResumeFromSleep => {
                        self.recover_state(&mut tracker, "wake")?;
                    }
                    crate::io::signals::SignalMessage::TimeChange => {
                        self.recover_state(&mut tracker, "clock jump")?;
                    }
                    crate::io::signals::SignalMessage::LocationUpdate(fix) => {
                        self.apply_location(&mut tracker, fix)?;
                    }
                    crate::io::signals::SignalMessage::GeoclueAgent { present } => {
                        self.apply_agent_state(present);
                    }
                    crate::io::signals::SignalMessage::Reload(config) => {
                        self.apply_reload(&mut tracker, *config)?;
                    }
                    crate::io::signals::SignalMessage::Adjust(request) => {
                        if let Err(e) = self.apply_adjustment(request) {
                            log_pipe!();
                            log_error!("Failed to apply adjustment: {e}");
                            log_indented!("Continuing with the previous adjustment");
                        }
                    }
                    crate::io::signals::SignalMessage::TestMode(test_params) => {
                        if self.signal_state.in_test_mode.load(Ordering::Relaxed) {
                            log_pipe!();
                            log_warning!("Already in test mode, ignoring new test request");
                            log_indented!("Exit the current test mode first (press Escape)");
                            log_end!();
                        } else {
                            #[cfg(debug_assertions)]
                            eprintln!(
                                "DEBUG: Main loop received test signal: {}K @ {}%",
                                test_params.temperature, test_params.gamma
                            );

                            self.signal_state
                                .in_test_mode
                                .store(true, Ordering::Relaxed);

                            let result = crate::commands::test::run_test_mode_loop(
                                test_params,
                                &mut self.backend,
                                &self.signal_state,
                                &self.runtime_state,
                                self.debug_enabled,
                            );

                            self.signal_state
                                .in_test_mode
                                .store(false, Ordering::Relaxed);

                            #[cfg(debug_assertions)]
                            eprintln!("DEBUG: Returned from test mode loop, resuming main loop");

                            result?;
                        }
                    }
                    crate::io::signals::SignalMessage::TestModeExit => {}
                    crate::io::signals::SignalMessage::Shutdown => {
                        #[cfg(debug_assertions)]
                        eprintln!(
                            "DEBUG: Main loop received shutdown signal (instant={})",
                            self.signal_state.instant_shutdown.load(Ordering::SeqCst)
                        );

                        self.signal_state.running.store(false, Ordering::SeqCst);
                    }
                },
                Err(RecvTimeoutError::Timeout) => {
                    #[cfg(debug_assertions)]
                    eprintln!("DEBUG: Sleep duration elapsed naturally");
                }
                Err(RecvTimeoutError::Disconnected) => {
                    if !self.signal_state.running.load(Ordering::SeqCst) {
                        #[cfg(debug_assertions)]
                        eprintln!("DEBUG: Channel disconnected during graceful shutdown");
                    } else {
                        log_pipe!();
                        log_error!("Signal handler disconnected unexpectedly");
                        log_indented!("Signals will no longer be processed");
                        log_indented!("Consider restarting sunsetr if signal handling is needed");
                    }
                }
            }
        }

        #[cfg(debug_assertions)]
        eprintln!(
            "DEBUG: Main loop exiting normally for PID: {}",
            std::process::id()
        );

        Ok(())
    }

    /// Compute how long to sleep before the next loop iteration.
    ///
    /// When a transitioning period would end within one update interval, this
    /// flags the tracker so the next iteration advances to the next period. It
    /// also emits the progress and next-period log lines as a side effect.
    fn determine_sleep_duration(
        runtime_state: &RuntimeState,
        tracker: &mut Context,
        debug_enabled: bool,
        should_log: bool,
    ) -> Result<Duration> {
        let sleep_duration = if runtime_state.period().is_transitioning() {
            let update_interval =
                Duration::from_secs(runtime_state.effective_update_interval_secs());

            if let Some(time_remaining) = runtime_state.time_until_transition_end() {
                if time_remaining < update_interval {
                    tracker.set_sleeping_to_boundary(true);

                    #[cfg(debug_assertions)]
                    eprintln!(
                        "DEBUG [determine_sleep_duration]: Sleeping to boundary, time_remaining={:.3}s",
                        time_remaining.as_secs_f64()
                    );

                    time_remaining + BOUNDARY_SLEEP_OVERSHOOT
                } else {
                    update_interval
                }
            } else {
                update_interval
            }
        } else {
            runtime_state.time_until_next_event()
        };

        if let Some(progress) = runtime_state.progress() {
            #[cfg(debug_assertions)]
            {
                let current_percentage = progress * 100.0;
                let percentage_change = if let Some(prev) = tracker.previous_progress() {
                    (current_percentage - prev * 100.0).abs()
                } else {
                    0.0
                };
                eprintln!(
                    "DEBUG: progress={progress:.6}, \
                         current_percentage={current_percentage:.4}, \
                         percentage_change={percentage_change:.4}, \
                         should_log={should_log}"
                );
            }

            if should_log {
                let percentage_str =
                    utils::format_progress_percentage(progress, tracker.previous_progress());

                let display_secs = utils::format_duration_seconds_ceil(sleep_duration);

                let log_message = format!(
                    "Transition {} complete. Next update in {} seconds",
                    percentage_str, display_secs
                );

                if debug_enabled {
                    log_block_start!("{}", log_message);
                } else if !tracker.first_transition_logged() {
                    log_block_start!("{}", log_message);
                    tracker.set_first_transition_logged(true);
                } else {
                    log_decorated!("{}", log_message);
                }
            }

            tracker.update_progress(Some(progress));
        } else {
            tracker.reset_for_stable_period();

            if debug_enabled && !runtime_state.period().is_static() {
                let now = crate::time::source::now();
                let next_transition_time_raw =
                    now + chrono::Duration::milliseconds(sleep_duration.as_millis() as i64);

                let millis = next_transition_time_raw.timestamp_millis();
                let remainder_millis = millis % 1000;
                let next_transition_time = if remainder_millis > 0 {
                    let next_second_millis = ((millis / 1000) + 1) * 1000;
                    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(next_second_millis)
                        .map(|utc| utc.with_timezone(&chrono::Local))
                        .unwrap_or(next_transition_time_raw)
                } else {
                    next_transition_time_raw
                };

                let next = runtime_state.period().next_period();
                let transition_info = format!(
                    "{} {} → {} {}",
                    runtime_state.period().display_name(),
                    runtime_state.period().symbol(),
                    next.display_name(),
                    next.symbol()
                );

                if let Some(times) = runtime_state.geo_times() {
                    let next_transition_city_tz =
                        next_transition_time.with_timezone(&times.coordinate_tz);

                    log_pipe!();
                    use chrono::Offset;
                    let city_offset = next_transition_city_tz.offset().fix();
                    let local_offset = next_transition_time.offset().fix();
                    let same_timezone = city_offset == local_offset;

                    if same_timezone {
                        log_debug!(
                            "Next transition will begin at: {} {}",
                            next_transition_city_tz.format("%H:%M:%S"),
                            transition_info
                        );
                    } else {
                        log_debug!(
                            "Next transition will begin at: {} [{}] {}",
                            next_transition_city_tz.format("%H:%M:%S"),
                            next_transition_time.format("%H:%M:%S"),
                            transition_info
                        );
                    }
                } else {
                    log_pipe!();
                    log_debug!(
                        "Next transition will begin at: {} {}",
                        next_transition_time.format("%H:%M:%S"),
                        transition_info
                    );
                }
            }

            let just_entered_stable = tracker
                .previous_period()
                .map(|prev| prev.is_transitioning())
                .unwrap_or(true);

            if just_entered_stable
                && sleep_duration >= Duration::from_secs(1)
                && !runtime_state.period().is_static()
            {
                let total_seconds = utils::format_duration_seconds_ceil(sleep_duration);
                let hours = total_seconds / 3600;
                let minutes = (total_seconds % 3600) / 60;
                let seconds = total_seconds % 60;

                if hours > 0 {
                    if minutes > 0 {
                        log_block_start!("Next transition in {} hours {} minutes", hours, minutes);
                    } else {
                        log_block_start!("Next transition in {} hours", hours);
                    }
                } else if minutes > 0 {
                    log_block_start!("Next transition in {} minutes {} seconds", minutes, seconds);
                } else {
                    log_block_start!("Next transition in {} seconds", seconds);
                }
            }
        }

        tracker.record_current_period(runtime_state.period());

        Ok(sleep_duration)
    }
}

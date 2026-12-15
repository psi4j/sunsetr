use super::*;
use crate::backend::ColorTemperatureBackend;
use crate::config::{Backend, Config, LocationSource, TransitionMode, UpdateInterval};
use crate::core::context::Context;
use crate::core::period::Period;
use crate::core::runtime_state::{
    AdjustOp, AdjustRequest, Adjustment, FieldAdjustment, RuntimeState,
};
use crate::io::signals::SignalState;
use serial_test::serial;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// Backend stub that records the last temperature/gamma it was asked to apply.
type Applied = Arc<Mutex<(u32, f64, f64)>>;

struct CaptureBackend {
    last: Applied,
}

impl ColorTemperatureBackend for CaptureBackend {
    fn apply_transition_state(
        &mut self,
        runtime_state: &RuntimeState,
        _running: &AtomicBool,
    ) -> Result<()> {
        let (t, g) = runtime_state.values();
        *self.last.lock().unwrap() = (t, g, runtime_state.config().tint);
        Ok(())
    }

    fn apply_startup_state(
        &mut self,
        runtime_state: &RuntimeState,
        running: &AtomicBool,
    ) -> Result<()> {
        self.apply_transition_state(runtime_state, running)
    }

    fn apply_temperature_gamma(
        &mut self,
        temperature: u32,
        gamma: f64,
        tint: f64,
        _running: &AtomicBool,
    ) -> Result<()> {
        *self.last.lock().unwrap() = (temperature, gamma, tint);
        Ok(())
    }

    fn backend_name(&self) -> &'static str {
        "Wayland"
    }
}

fn static_mode_config() -> Config {
    Config {
        backend: Backend::Wayland,
        transition_mode: TransitionMode::Static,
        tint: 0.0,
        smoothing: true,
        startup_duration: 0.2,
        shutdown_duration: 0.2,
        adaptive_interval: 50,
        night_temp: 3300,
        day_temp: 6500,
        night_gamma: 90.0,
        day_gamma: 100.0,
        update_interval: UpdateInterval::Fixed(60),
        static_temp: Some(6500),
        static_gamma: Some(100.0),
        sunset: None,
        sunrise: None,
        transition_duration: crate::common::constants::DEFAULT_TRANSITION_DURATION_MIN,
        location_source: crate::config::LocationSource::Manual,
        latitude: None,
        longitude: None,
    }
}

fn geo_adaptive_config() -> Config {
    Config {
        backend: Backend::Wayland,
        transition_mode: TransitionMode::Geo,
        tint: 0.0,
        smoothing: true,
        startup_duration: 0.2,
        shutdown_duration: 0.2,
        adaptive_interval: 50,
        night_temp: 3300,
        day_temp: 6500,
        night_gamma: 90.0,
        day_gamma: 100.0,
        update_interval: UpdateInterval::Adaptive,
        static_temp: Some(6500),
        static_gamma: Some(100.0),
        sunset: None,
        sunrise: None,
        transition_duration: crate::common::constants::DEFAULT_TRANSITION_DURATION_MIN,
        location_source: crate::config::LocationSource::Manual,
        latitude: Some(51.5074),
        longitude: Some(-0.1278),
    }
}

fn empty_signal_state() -> SignalState {
    let (signal_sender, signal_receiver) = std::sync::mpsc::channel();
    SignalState {
        running: Arc::new(AtomicBool::new(true)),
        signal_receiver,
        signal_sender,
        interrupt: Arc::new(AtomicBool::new(false)),
        in_test_mode: Arc::new(AtomicBool::new(false)),
        instant_shutdown: Arc::new(AtomicBool::new(false)),
        current_preset: Arc::new(Mutex::new(None)),
    }
}

/// `recover_state` must clear the shared interrupt flag at entry. Otherwise
/// its own `SmoothTransition::reload` reads the flag on the first frame and
/// aborts after applying only the start values.
#[test]
#[serial]
fn recover_state_does_not_self_abort_on_pre_set_interrupt() {
    let config = static_mode_config();
    let last = Arc::new(Mutex::new((0u32, 0.0f64, 0.0f64)));

    let backend = Box::new(CaptureBackend { last: last.clone() });
    let runtime_state = RuntimeState::new(
        Period::Night,
        &config,
        crate::core::schedule::Schedule::from_config(&config, None),
        chrono::Local::now(),
    );
    let signal_state = empty_signal_state();
    let interrupt = signal_state.interrupt.clone();

    // Reproduce what the dbus monitor did just before sending
    // ResumeFromSleep into the channel.
    interrupt.store(true, Ordering::SeqCst);

    let mut core = Core::new(CoreParams {
        backend,
        runtime_state,
        signal_state,
        debug_enabled: false,
        bypass_smoothing: false,
        ipc_notifier: None,
        geoclue: None,
    });

    let mut tracker = Context::new();
    core.recover_state(&mut tracker, "wake")
        .expect("recover_state returned an error");

    let (temp, gamma, _) = *last.lock().unwrap();
    assert_eq!(
        temp, 6500,
        "recovery transition stopped at the start (night) temperature; \
         it self-aborted on the pre-set interrupt"
    );
    assert!(
        (gamma - 100.0).abs() < 0.01,
        "recovery transition stopped at the start (night) gamma {}; \
         it self-aborted on the pre-set interrupt",
        gamma,
    );
    assert!(
        !interrupt.load(Ordering::SeqCst),
        "interrupt flag should be cleared by recover_state"
    );
}

/// A reload that moves only future timing, with the current values, period,
/// and preset all unchanged, must still be adopted. A discarded reload leaves
/// the instance sleeping toward the old schedule's boundaries and reporting
/// the old next-period time over IPC.
#[test]
#[serial]
fn reload_adopts_config_that_changes_only_future_timing() {
    let now = chrono::Local::now();
    let clock_config = |sunset_offset_hours: i64| {
        let mut config = static_mode_config();
        config.transition_mode = TransitionMode::Center;
        config.sunrise = Some(
            (now - chrono::Duration::hours(6))
                .format("%H:%M:%S")
                .to_string(),
        );
        config.sunset = Some(
            (now + chrono::Duration::hours(sunset_offset_hours))
                .format("%H:%M:%S")
                .to_string(),
        );
        config
    };

    let config = clock_config(6);
    let schedule = crate::core::schedule::Schedule::from_config(&config, None);
    let period = schedule
        .as_ref()
        .expect("clock config yields a schedule")
        .current_period(now);
    let runtime_state = RuntimeState::new(period, &config, schedule, now);

    let signal_state = empty_signal_state();
    *signal_state.current_preset.lock().unwrap() =
        crate::state::preset::get_active_preset().ok().flatten();

    let last = Arc::new(Mutex::new((0u32, 0.0f64, 0.0f64)));
    let mut core = Core::new(CoreParams {
        backend: Box::new(CaptureBackend { last }),
        runtime_state,
        signal_state,
        debug_enabled: false,
        bypass_smoothing: false,
        ipc_notifier: None,
        geoclue: None,
    });

    let new_config = clock_config(5);
    core.handle_config_reload(new_config.clone())
        .expect("reload returned an error");

    assert_eq!(
        core.runtime_state.config().sunset,
        new_config.sunset,
        "reload with unchanged values and period discarded the new config"
    );
}

/// A reload that changes only the tint leaves temperature and gamma as they
/// are, so it must still reach the backend or the display keeps the old tint
/// until the next period change.
#[test]
#[serial]
fn reload_applies_a_tint_only_change() {
    let config = static_mode_config();
    let runtime_state = RuntimeState::new(
        Period::Static,
        &config,
        crate::core::schedule::Schedule::from_config(&config, None),
        chrono::Local::now(),
    );

    let signal_state = empty_signal_state();
    *signal_state.current_preset.lock().unwrap() =
        crate::state::preset::get_active_preset().ok().flatten();

    let last = Arc::new(Mutex::new((0u32, 0.0f64, 0.0f64)));
    let mut core = Core::new(CoreParams {
        backend: Box::new(CaptureBackend { last: last.clone() }),
        runtime_state,
        signal_state,
        debug_enabled: false,
        bypass_smoothing: false,
        ipc_notifier: None,
        geoclue: None,
    });

    let mut new_config = config;
    new_config.tint = -4.0;
    core.handle_config_reload(new_config)
        .expect("reload returned an error");

    let (_, _, tint) = *last.lock().unwrap();
    assert_eq!(tint, -4.0, "tint-only reload never reached the backend");
}

/// The adaptive update interval must position the current time within the same
/// timezone frame as the transition window. When the configured coordinates sit
/// in a different timezone than the system clock, mixing a coordinate-frame
/// current time with a local-frame window pins the position to the window end
/// and floors the interval to 1 second, forcing an update every second.
#[test]
fn adaptive_interval_uses_coordinate_frame_for_geo() {
    use crate::geo::solar::SolarTimes;
    use crate::geo::times::GeoTimes;
    use chrono::{Local, NaiveTime, TimeZone};
    use std::time::Duration as StdDuration;

    let solar_result = SolarTimes {
        sunset_time: NaiveTime::from_hms_opt(19, 30, 0).unwrap(),
        sunrise_time: NaiveTime::from_hms_opt(5, 30, 0).unwrap(),
        sunset_duration: StdDuration::from_secs(3600),
        sunrise_duration: StdDuration::from_secs(3600),
        sunset_plus_10_start: NaiveTime::from_hms_opt(19, 0, 0).unwrap(),
        sunset_minus_2_end: NaiveTime::from_hms_opt(20, 0, 0).unwrap(),
        sunrise_minus_2_start: NaiveTime::from_hms_opt(5, 0, 0).unwrap(),
        sunrise_plus_10_end: NaiveTime::from_hms_opt(6, 0, 0).unwrap(),
        civil_dawn: NaiveTime::from_hms_opt(4, 45, 0).unwrap(),
        civil_dusk: NaiveTime::from_hms_opt(20, 15, 0).unwrap(),
        golden_hour_start: NaiveTime::from_hms_opt(18, 30, 0).unwrap(),
        golden_hour_end: NaiveTime::from_hms_opt(6, 30, 0).unwrap(),
        city_timezone: chrono_tz::Europe::London,
        used_extreme_latitude_fallback: false,
        fallback_duration_minutes: 0,
    };

    let now = Local.with_ymd_and_hms(2024, 6, 21, 12, 0, 0).unwrap();
    let base_date = now.date_naive();
    let times =
        GeoTimes::from_solar_result(&solar_result, base_date, now, 51.5074, -0.1278).unwrap();

    let config = geo_adaptive_config();

    // current_time is the instant whose London wall clock reads 19:30, the
    // midpoint of the 19:00-20:00 sunset window. The schedule converts it into
    // the coordinate frame, so the interval uses the coordinate-frame window.
    let current_time = times
        .coordinate_tz
        .from_local_datetime(&base_date.and_hms_opt(19, 30, 0).unwrap())
        .single()
        .unwrap()
        .with_timezone(&Local);
    let state = RuntimeState::new(
        Period::Sunset,
        &config,
        crate::core::schedule::Schedule::from_config(&config, Some(times.clone())),
        current_time,
    );

    // The pre-fix code mixed a local-frame window with the coordinate-frame
    // current time, clamping the position to the window end and flooring the
    // interval to 1 second. At the midpoint of this 1-hour window the correct
    // value is 36 seconds.
    let interval = state.effective_update_interval_secs();
    assert_eq!(interval, 36, "interval at the window midpoint");
}

/// An output object that is not backed by a compositor.
fn inert_output() -> WlOutput {
    let (stream, _) = std::os::unix::net::UnixStream::pair().unwrap();
    let connection = Connection::from_socket(stream).unwrap();
    WlOutput::inert(connection.backend().downgrade())
}

#[test]
fn watcher_reports_an_output_arriving() {
    let mut state = super::HotplugWatcherState::default();
    state.add_output(7, inert_output());
    assert!(state.take_changed());
    assert!(!state.take_changed(), "take_changed must clear the flag");
}

#[test]
fn watcher_reports_a_known_output_leaving() {
    let mut state = super::HotplugWatcherState::default();
    state.add_output(7, inert_output());
    state.take_changed();

    state.remove_output(7);
    assert!(state.take_changed());
}

#[test]
fn watcher_ignores_removal_of_a_name_that_was_not_an_output() {
    let mut state = super::HotplugWatcherState::default();
    state.add_output(7, inert_output());
    state.take_changed();

    state.remove_output(3);
    assert!(!state.take_changed());
}

#[test]
fn watcher_does_not_report_the_same_output_leaving_twice() {
    let mut state = super::HotplugWatcherState::default();
    state.add_output(7, inert_output());
    state.take_changed();

    state.remove_output(7);
    assert!(state.take_changed());

    state.remove_output(7);
    assert!(!state.take_changed());
}

#[test]
fn watcher_guard_clears_liveness_and_wakes_the_main_loop() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let alive = Arc::new(AtomicBool::new(true));
    let (tx, rx) = std::sync::mpsc::channel();

    drop(super::WatcherAliveGuard {
        alive: Arc::clone(&alive),
        sender: tx,
    });

    assert!(!alive.load(Ordering::SeqCst));
    assert!(matches!(
        rx.try_recv(),
        Ok(crate::io::signals::SignalMessage::HotplugCheck)
    ));
}

/// A clock-mode state in the middle of the sunset transition. Center mode
/// places the transition around the sunset time, so `sunset = now` lands near
/// progress 0.5.
fn mid_sunset_state() -> RuntimeState {
    let now = chrono::Local::now();
    let mut config = static_mode_config();
    config.transition_mode = TransitionMode::Center;
    config.sunrise = Some(
        (now - chrono::Duration::hours(6))
            .format("%H:%M:%S")
            .to_string(),
    );
    config.sunset = Some(now.format("%H:%M:%S").to_string());

    let schedule = crate::core::schedule::Schedule::from_config(&config, None);
    let period = schedule
        .as_ref()
        .expect("clock config yields a schedule")
        .current_period(now);
    let state = RuntimeState::new(period, &config, schedule, now);
    assert_eq!(state.period(), Period::Sunset);
    state
}

fn offset(temp: i32, gamma: f64) -> Adjustment {
    Adjustment {
        temp: FieldAdjustment::Offset(temp),
        gamma: FieldAdjustment::Offset(gamma),
    }
}

fn hold(temp: i32, gamma: f64) -> Adjustment {
    Adjustment {
        temp: FieldAdjustment::Hold(temp),
        gamma: FieldAdjustment::Hold(gamma),
    }
}

#[test]
fn adjustment_shifts_values_by_exactly_the_offset_mid_transition() {
    let base = mid_sunset_state();
    let (base_temp, base_gamma) = base.values();

    let adjusted = base.with_adjustment(offset(500, -5.0));
    let (temp, gamma) = adjusted.values();

    assert_eq!(temp, base_temp + 500);
    assert!((gamma - (base_gamma - 5.0)).abs() < 1e-9);
}

#[test]
fn a_hold_replaces_the_scheduled_value() {
    let base = mid_sunset_state();
    let held = base.with_adjustment(hold(4000, 80.0));
    assert_eq!(held.values(), (4000, 80.0));

    let (later, _) = held.with_next_period();
    assert_eq!(later.values(), (4000, 80.0));
}

#[test]
fn adjusted_values_clamp_to_the_supported_range() {
    use crate::common::constants::{MAXIMUM_GAMMA, MAXIMUM_TEMP, MINIMUM_GAMMA, MINIMUM_TEMP};

    let base = RuntimeState::new(
        Period::Static,
        &static_mode_config(),
        None,
        chrono::Local::now(),
    );

    let high = base.with_adjustment(offset(1_000_000, 1_000.0));
    assert_eq!(high.values(), (MAXIMUM_TEMP, MAXIMUM_GAMMA));
    let low = base.with_adjustment(offset(-1_000_000, -1_000.0));
    assert_eq!(low.values(), (MINIMUM_TEMP, MINIMUM_GAMMA));

    let high = base.with_adjustment(hold(1_000_000, 1_000.0));
    assert_eq!(high.values(), (MAXIMUM_TEMP, MAXIMUM_GAMMA));
    let low = base.with_adjustment(hold(-5, -5.0));
    assert_eq!(low.values(), (MINIMUM_TEMP, MINIMUM_GAMMA));
}

#[test]
fn adjustment_survives_every_rebuild() {
    let adjustment = Adjustment {
        temp: FieldAdjustment::Offset(-300),
        gamma: FieldAdjustment::Hold(7.5),
    };
    let state = mid_sunset_state().with_adjustment(adjustment);
    assert_eq!(
        RuntimeState::new(Period::Static, state.config(), None, chrono::Local::now()).adjustment(),
        Adjustment::default()
    );

    let (current, _) = state.with_current_period();
    assert_eq!(current.adjustment(), adjustment);

    let (next, _) = state.with_next_period();
    assert_eq!(next.adjustment(), adjustment);

    let reloaded = state
        .with_config(state.config())
        .expect("reloading the same config succeeds");
    assert_eq!(reloaded.adjustment(), adjustment);
}

const LONDON: (f64, f64) = (51.5074, -0.1278);
const TOKYO: (f64, f64) = (35.6762, 139.6503);

fn geo_core(location_source: LocationSource) -> (Core, Applied) {
    let mut config = geo_adaptive_config();
    config.location_source = location_source;
    config.latitude = Some(LONDON.0);
    config.longitude = Some(LONDON.1);
    let now = chrono::Local::now();
    let times = crate::geo::times::GeoTimes::from_config(&config).unwrap();
    let schedule = crate::core::schedule::Schedule::from_config(&config, times);
    let period = schedule.as_ref().unwrap().current_period(now);
    let runtime_state = RuntimeState::new(period, &config, schedule, now);

    let last = Arc::new(Mutex::new((0u32, 0.0f64, 0.0f64)));
    let core = Core::new(CoreParams {
        backend: Box::new(CaptureBackend { last: last.clone() }),
        runtime_state,
        signal_state: empty_signal_state(),
        debug_enabled: false,
        bypass_smoothing: true,
        ipc_notifier: None,
        geoclue: None,
    });
    (core, last)
}

fn live_coordinates(core: &Core) -> (f64, f64) {
    core.runtime_state.geo_times().unwrap().coordinates()
}

/// Run `body` with the state directory in an empty temporary directory.
/// Applying a fix writes the cache, so every test that does so runs here.
fn with_temp_state_home(body: impl FnOnce()) {
    let dir = tempfile::tempdir().unwrap();
    let previous = std::env::var("XDG_STATE_HOME").ok();
    unsafe {
        std::env::set_var("XDG_STATE_HOME", dir.path());
    }
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body));
    unsafe {
        match previous {
            Some(value) => std::env::set_var("XDG_STATE_HOME", value),
            None => std::env::remove_var("XDG_STATE_HOME"),
        }
    }
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[test]
#[serial]
fn location_update_moves_the_geo_schedule_and_applies() {
    with_temp_state_home(|| {
        let (mut core, last) = geo_core(LocationSource::Geoclue);
        let mut tracker = Context::new();

        core.apply_location(&mut tracker, Fix::live(TOKYO.0, TOKYO.1))
            .unwrap();

        assert_eq!(live_coordinates(&core), TOKYO);
        assert_eq!(
            core.runtime_state.geo_times().unwrap().coordinate_tz,
            chrono_tz::Asia::Tokyo
        );
        assert_ne!(*last.lock().unwrap(), (0, 0.0, 0.0));
        let written = crate::state::location::read_cached_fix().unwrap();
        assert_eq!((written.latitude, written.longitude), (35.68, 139.65));
    });
}

#[test]
#[serial]
fn location_update_within_the_floor_keeps_the_current_location() {
    with_temp_state_home(|| {
        let (mut core, last) = geo_core(LocationSource::Geoclue);
        core.apply_location(&mut Context::new(), Fix::live(LONDON.0, LONDON.1))
            .unwrap();
        *last.lock().unwrap() = (0, 0.0, 0.0);
        let mut tracker = Context::new();

        core.apply_location(&mut tracker, Fix::live(LONDON.0 + 0.02, LONDON.1))
            .unwrap();

        assert_eq!(live_coordinates(&core), LONDON);
        assert_eq!(*last.lock().unwrap(), (0, 0.0, 0.0));
    });
}

#[test]
#[serial]
fn location_update_caps_the_latitude_at_65_degrees() {
    with_temp_state_home(|| {
        let (mut core, _) = geo_core(LocationSource::Geoclue);
        let mut tracker = Context::new();

        core.apply_location(&mut tracker, Fix::live(69.65, 18.96))
            .unwrap();

        assert_eq!(live_coordinates(&core), (65.0, 18.96));
    });
}

#[test]
fn location_update_is_ignored_under_the_manual_source() {
    let (mut core, last) = geo_core(LocationSource::Manual);
    let mut tracker = Context::new();

    core.apply_location(&mut tracker, Fix::live(TOKYO.0, TOKYO.1))
        .unwrap();

    assert_eq!(live_coordinates(&core), LONDON);
    assert_eq!(*last.lock().unwrap(), (0, 0.0, 0.0));
}

#[test]
fn a_missing_agent_keeps_the_schedule_in_use() {
    let (core, last) = geo_core(LocationSource::Geoclue);

    core.apply_agent_state(false);

    assert_eq!(live_coordinates(&core), LONDON);
    assert_eq!(*last.lock().unwrap(), (0, 0.0, 0.0));
}

#[test]
fn reload_keeps_live_coordinates_only_under_geoclue() {
    let (core, _) = geo_core(LocationSource::Geoclue);
    let live = core
        .runtime_state
        .with_location(Fix::live(TOKYO.0, TOKYO.1))
        .unwrap();
    assert_eq!(live.geo_times().unwrap().coordinates(), TOKYO);

    let reloaded = live.with_config(live.config()).unwrap();
    assert_eq!(reloaded.geo_times().unwrap().coordinates(), TOKYO);

    let mut manual = live.config().clone();
    manual.location_source = LocationSource::Manual;
    let reloaded = live.with_config(&manual).unwrap();
    assert_eq!(reloaded.geo_times().unwrap().coordinates(), LONDON);
}

fn geoclue_config_without_coordinates() -> Config {
    let mut config = geo_adaptive_config();
    config.location_source = LocationSource::Geoclue;
    config.latitude = None;
    config.longitude = None;
    config
}

#[test]
fn reload_into_geoclue_takes_the_threads_last_fix_when_no_schedule_remains() {
    let (mut core, _) = core_with(&static_mode_config(), empty_signal_state());
    let (sender, _receiver) = std::sync::mpsc::channel();
    let monitor = GeoclueMonitor::new(sender, false);
    monitor.store_fix(Fix::live(TOKYO.0, TOKYO.1));
    core.geoclue = Some(monitor);

    let target = core
        .state_for_config(&geoclue_config_without_coordinates())
        .unwrap();

    assert_eq!(target.geo_times().unwrap().coordinates(), TOKYO);
}

#[test]
#[serial]
fn reload_into_geoclue_without_a_fix_is_refused_whatever_the_file_says() {
    with_temp_state_home(|| {
        let (core, _) = core_with(&static_mode_config(), empty_signal_state());
        let mut config = geo_adaptive_config();
        config.location_source = LocationSource::Geoclue;

        assert!(core.state_for_config(&config).is_err());
    });
}

fn monitor_knowing(agent_present: Option<bool>) -> GeoclueMonitor {
    let (sender, _receiver) = std::sync::mpsc::channel();
    let monitor = GeoclueMonitor::new(sender, false);
    if let Some(present) = agent_present {
        monitor.store_agent(present);
    }
    monitor
}

#[test]
#[serial]
fn reload_into_geoclue_applies_the_cached_fix_while_the_agent_is_unknown() {
    with_temp_state_home(|| {
        crate::state::location::write_cached_fix(Fix::live(TOKYO.0, TOKYO.1)).unwrap();
        let (mut core, _) = core_with(&static_mode_config(), empty_signal_state());
        core.geoclue = Some(monitor_knowing(None));

        let target = core
            .state_for_config(&geoclue_config_without_coordinates())
            .unwrap();

        let fix = target.geo_times().unwrap().fix().unwrap();
        assert!(fix.cached);
        assert_eq!((fix.latitude, fix.longitude), (35.68, 139.65));
    });
}

#[test]
#[serial]
fn reload_into_geoclue_is_refused_while_the_agent_is_missing_despite_a_cached_fix() {
    with_temp_state_home(|| {
        crate::state::location::write_cached_fix(Fix::live(TOKYO.0, TOKYO.1)).unwrap();
        let (mut core, _) = core_with(&static_mode_config(), empty_signal_state());
        core.geoclue = Some(monitor_knowing(Some(false)));

        assert!(
            core.state_for_config(&geoclue_config_without_coordinates())
                .is_err()
        );
    });
}

#[test]
#[serial]
fn switching_a_manual_schedule_to_geoclue_does_not_keep_the_configured_coordinates() {
    with_temp_state_home(|| {
        let (mut core, _) = geo_core(LocationSource::Manual);
        core.geoclue = Some(monitor_knowing(Some(false)));
        let mut config = core.runtime_state.config().clone();
        config.location_source = LocationSource::Geoclue;

        assert!(core.state_for_config(&config).is_err());
    });
}

#[test]
#[serial]
fn a_live_fix_replaces_a_cached_one_within_the_floor_and_is_cached() {
    with_temp_state_home(|| {
        let (mut core, _) = geo_core(LocationSource::Geoclue);
        let cached = Fix {
            cached: true,
            ..Fix::live(LONDON.0, LONDON.1)
        };
        core.runtime_state = core.runtime_state.with_location(cached).unwrap();
        let mut tracker = Context::new();

        core.apply_location(&mut tracker, Fix::live(LONDON.0 + 0.02, LONDON.1))
            .unwrap();

        let fix = core.runtime_state.geo_times().unwrap().fix().unwrap();
        assert!(!fix.cached);
        assert_eq!(fix.latitude, LONDON.0 + 0.02);
        let written = crate::state::location::read_cached_fix().unwrap();
        assert_eq!((written.latitude, written.longitude), (51.53, -0.13));
    });
}

fn core_with(config: &Config, signal_state: SignalState) -> (Core, Applied) {
    let last = Arc::new(Mutex::new((0u32, 0.0f64, 0.0f64)));
    let runtime_state = RuntimeState::new(
        Period::Static,
        config,
        crate::core::schedule::Schedule::from_config(config, None),
        chrono::Local::now(),
    );
    let core = Core::new(CoreParams {
        backend: Box::new(CaptureBackend { last: last.clone() }),
        runtime_state,
        signal_state,
        debug_enabled: false,
        bypass_smoothing: false,
        ipc_notifier: None,
        geoclue: None,
    });
    (core, last)
}

#[test]
#[serial]
fn preset_switch_clears_the_adjustment_on_reload() {
    let config = static_mode_config();
    let signal_state = empty_signal_state();
    *signal_state.current_preset.lock().unwrap() = Some("previous-test-preset".to_string());
    let (mut core, last) = core_with(&config, signal_state);
    core.runtime_state = core.runtime_state.with_adjustment(hold(4000, 100.0));

    core.handle_config_reload(config)
        .expect("reload returned an error");

    assert_eq!(core.runtime_state.adjustment(), Adjustment::default());
    assert_eq!(last.lock().unwrap().0, 6500);
}

/// One preset switch reaches Core as several `Reload` messages, from the file
/// watcher and from SIGUSR2. The first one handled must fold in the rest and
/// apply the latest config once.
#[test]
#[serial]
fn reload_folds_queued_reloads_and_applies_the_latest() {
    let config = static_mode_config();
    let (mut core, last) = core_with(&config, empty_signal_state());
    let mut first = config.clone();
    first.static_temp = Some(5000);
    let mut latest = config.clone();
    latest.static_temp = Some(4000);
    for queued in [first, latest.clone()] {
        core.signal_state
            .signal_sender
            .send(crate::io::signals::SignalMessage::Reload(Box::new(queued)))
            .unwrap();
    }

    core.handle_config_reload(config)
        .expect("reload returned an error");

    assert_eq!(core.runtime_state.config(), &latest);
    assert_eq!(last.lock().unwrap().0, 4000);
    assert!(core.signal_state.signal_receiver.try_recv().is_err());
}

fn temp_delta(temp: i32) -> AdjustRequest {
    AdjustRequest {
        temp: Some(AdjustOp::Delta(temp)),
        ..AdjustRequest::default()
    }
}

fn gamma_delta(gamma: f64) -> AdjustRequest {
    AdjustRequest {
        gamma: Some(AdjustOp::Delta(gamma)),
        ..AdjustRequest::default()
    }
}

fn static_request(temp: AdjustOp<i32>) -> AdjustRequest {
    AdjustRequest {
        is_static: true,
        temp: Some(temp),
        ..AdjustRequest::default()
    }
}

#[test]
fn adjust_request_moves_an_offset_and_resets_it() {
    let held = offset(-300, 2.0);
    let scheduled = (6500, 100.0);
    assert_eq!(temp_delta(-200).resolve(held, scheduled), offset(-500, 2.0));

    let reset = AdjustRequest {
        reset: true,
        ..AdjustRequest::default()
    };
    assert_eq!(reset.resolve(held, scheduled), Adjustment::default());
    assert_eq!(
        reset.resolve(hold(4000, 80.0), scheduled),
        Adjustment::default()
    );
}

/// Whatever the stored offset is and wherever the schedule has moved since,
/// a step is measured from the displayed value.
#[test]
fn adjust_request_steps_stop_at_the_limit_and_step_back_from_it() {
    use crate::common::constants::{MAXIMUM_GAMMA, MAXIMUM_TEMP, MINIMUM_GAMMA, MINIMUM_TEMP};

    let scheduled = (6500, 100.0);
    assert_eq!(
        temp_delta(i32::MAX).resolve(offset(1, 0.0), scheduled).temp,
        FieldAdjustment::Offset(MAXIMUM_TEMP as i32 - 6500)
    );
    assert_eq!(
        temp_delta(i32::MIN).resolve(offset(1, 0.0), scheduled).temp,
        FieldAdjustment::Offset(MINIMUM_TEMP as i32 - 6500)
    );

    let up = gamma_delta(150.0).resolve(Adjustment::default(), scheduled);
    assert_eq!(up.gamma, FieldAdjustment::Offset(MAXIMUM_GAMMA - 100.0));
    assert_eq!(
        gamma_delta(-5.0).resolve(up, scheduled).gamma,
        FieldAdjustment::Offset(95.0)
    );

    let past_the_limit_at_night = offset(0, 115.0);
    assert_eq!(
        past_the_limit_at_night.apply(scheduled.0, scheduled.1).1,
        MAXIMUM_GAMMA
    );
    assert_eq!(
        gamma_delta(-5.0)
            .resolve(past_the_limit_at_night, scheduled)
            .gamma,
        FieldAdjustment::Offset(95.0)
    );

    let night = (3300, 85.0);
    let down = gamma_delta(-100.0).resolve(Adjustment::default(), night);
    assert_eq!(down.gamma, FieldAdjustment::Offset(MINIMUM_GAMMA - 85.0));
    assert_eq!(
        gamma_delta(5.0).resolve(down, night).gamma,
        FieldAdjustment::Offset(MINIMUM_GAMMA - 80.0)
    );
    let assign_low = AdjustRequest {
        is_static: true,
        gamma: Some(AdjustOp::Assign(5.0)),
        ..AdjustRequest::default()
    };
    assert_eq!(
        assign_low.resolve(Adjustment::default(), night).gamma,
        FieldAdjustment::Hold(MINIMUM_GAMMA)
    );

    assert_eq!(
        gamma_delta(150.0)
            .resolve(hold(6500, 100.0), scheduled)
            .gamma,
        FieldAdjustment::Hold(MAXIMUM_GAMMA)
    );
    let assign = AdjustRequest {
        is_static: true,
        gamma: Some(AdjustOp::Assign(250.0)),
        ..AdjustRequest::default()
    };
    assert_eq!(
        assign.resolve(Adjustment::default(), scheduled).gamma,
        FieldAdjustment::Hold(MAXIMUM_GAMMA)
    );
}

/// A static request holds the value the display shows now, moved by the
/// delta, and a hold then stays until reset no matter how it is moved.
#[test]
fn adjust_request_holds_are_sticky() {
    let scheduled = (6500, 100.0);

    assert_eq!(
        static_request(AdjustOp::Assign(3500)).resolve(offset(-300, 2.0), scheduled),
        Adjustment {
            temp: FieldAdjustment::Hold(3500),
            gamma: FieldAdjustment::Offset(2.0),
        }
    );
    assert_eq!(
        static_request(AdjustOp::Delta(-200))
            .resolve(offset(-300, 2.0), scheduled)
            .temp,
        FieldAdjustment::Hold(6000)
    );
    assert_eq!(
        static_request(AdjustOp::Delta(-200))
            .resolve(hold(3500, 80.0), scheduled)
            .temp,
        FieldAdjustment::Hold(3300)
    );
    assert_eq!(
        temp_delta(-200).resolve(hold(3500, 80.0), scheduled).temp,
        FieldAdjustment::Hold(3300)
    );
    assert_eq!(
        static_request(AdjustOp::Assign(4000))
            .resolve(hold(3500, 80.0), scheduled)
            .temp,
        FieldAdjustment::Hold(4000)
    );

    let freeze = AdjustRequest {
        is_static: true,
        ..AdjustRequest::default()
    };
    assert_eq!(
        freeze.resolve(offset(-300, 2.0), scheduled),
        hold(6200, 102.0)
    );
    assert_eq!(
        freeze.resolve(hold(3500, 80.0), scheduled),
        hold(3500, 80.0)
    );
    assert_eq!(
        freeze.resolve(
            Adjustment {
                temp: FieldAdjustment::Hold(3500),
                gamma: FieldAdjustment::Offset(2.0),
            },
            scheduled
        ),
        hold(3500, 102.0)
    );
}

#[test]
#[serial]
fn apply_adjustment_sums_the_queued_requests() {
    let config = static_mode_config();
    let (mut core, last) = core_with(&config, empty_signal_state());
    for delta in [-200, -600] {
        core.signal_state
            .signal_sender
            .send(crate::io::signals::SignalMessage::Adjust(temp_delta(delta)))
            .unwrap();
    }

    core.apply_adjustment(temp_delta(-100))
        .expect("adjustment returned an error");

    assert_eq!(
        core.runtime_state.adjustment().temp,
        FieldAdjustment::Offset(-900)
    );
    assert_eq!(last.lock().unwrap().0, 5600);
    assert!(core.signal_state.signal_receiver.try_recv().is_err());
}

/// A queued static delta holds the value the request before it produces, so
/// the queue must resolve in order rather than as one summed request.
#[test]
#[serial]
fn apply_adjustment_resolves_queued_requests_in_order() {
    let config = static_mode_config();
    let (mut core, last) = core_with(&config, empty_signal_state());
    core.signal_state
        .signal_sender
        .send(crate::io::signals::SignalMessage::Adjust(static_request(
            AdjustOp::Delta(-100),
        )))
        .unwrap();

    core.apply_adjustment(temp_delta(-100))
        .expect("adjustment returned an error");

    assert_eq!(
        core.runtime_state.adjustment().temp,
        FieldAdjustment::Hold(6300)
    );
    assert_eq!(last.lock().unwrap().0, 6300);
}

#[test]
#[serial]
fn apply_adjustment_adds_the_delta_to_the_held_offset() {
    let config = static_mode_config();
    let (mut core, last) = core_with(&config, empty_signal_state());
    core.runtime_state = core.runtime_state.with_adjustment(offset(-500, 0.0));

    core.apply_adjustment(temp_delta(-100))
        .expect("adjustment returned an error");

    assert_eq!(
        core.runtime_state.adjustment().temp,
        FieldAdjustment::Offset(-600)
    );
    assert_eq!(last.lock().unwrap().0, 5900);
}

/// A message that is not an `Adjust` interrupts the smooth transition. The
/// display must still land on the adjusted target and the message must stay
/// queued for the main loop.
#[test]
#[serial]
fn apply_adjustment_lands_on_target_when_interrupted_by_a_reload() {
    let config = static_mode_config();
    let (mut core, last) = core_with(&config, empty_signal_state());
    let sender = core.signal_state.signal_sender.clone();
    let interrupt = core.signal_state.interrupt.clone();
    let reload_config = config.clone();
    let interrupter = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(50));
        interrupt.store(true, Ordering::SeqCst);
        sender
            .send(crate::io::signals::SignalMessage::Reload(Box::new(
                reload_config,
            )))
            .unwrap();
    });

    core.apply_adjustment(temp_delta(-500))
        .expect("adjustment returned an error");
    interrupter.join().unwrap();

    assert_eq!(last.lock().unwrap().0, 6000);
    assert!(matches!(
        core.signal_state.signal_receiver.try_recv(),
        Ok(crate::io::signals::SignalMessage::Reload(_))
    ));
}

#[test]
fn adjustment_is_zero_at_display_precision() {
    assert!(offset(0, 0.1 + 0.1 + 0.1 - 0.3).is_zero());
    assert!(offset(0, 0.04).is_zero());
    assert!(!offset(0, 0.1).is_zero());
    assert!(!offset(1, 0.0).is_zero());
    assert!(!hold(0, 0.0).is_zero());
}

#[test]
fn adjustment_display_marks_holds() {
    assert_eq!(offset(-300, 5.0).to_string(), "-300K, +5.0%");
    assert_eq!(hold(3500, 90.0).to_string(), "=3500K, =90.0%");
}

#[test]
fn has_same_effective_values_sees_an_adjustment() {
    let base = mid_sunset_state();
    let adjusted = base.with_adjustment(offset(0, 1.0));

    assert!(base.has_same_effective_values(&base.clone()));
    assert!(!base.has_same_effective_values(&adjusted));
}

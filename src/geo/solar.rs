//! Solar position calculations for sunrise/sunset times and twilight transitions.
//!
//! Calculates sunrise and sunset times from geographic coordinates, with
//! special handling for extreme latitudes where standard astronomical
//! calculations break down.
//!
//! ## Solar elevation angles
//!
//! Transitions are computed from these elevation angles:
//! - `day_elevation` (default +10 degrees): transition start (sunset) / end (sunrise)
//! - 0 degrees: actual sunrise/sunset (geometric horizon)
//! - `night_elevation` (default -2 degrees): transition end (sunset) / start (sunrise)
//! - -6 degrees: civil twilight, used for baseline calculations
//!
//! The default +10 to -2 degree band gives longer, more natural sunset/sunrise
//! transition windows than the traditional 0 to -6 degree civil twilight band.
//!
//! ## Extreme latitudes
//!
//! Above 55 degrees, solar calculations can produce invalid results. When that
//! is detected, the module falls back to seasonal durations: 25 minutes in
//! summer for midnight sun, 45 minutes in winter for polar night.

use anyhow::Result;
use chrono::{Datelike, NaiveDate, NaiveTime};
use std::time::Duration;

use crate::common::constants::{DEFAULT_DAY_ELEVATION, DEFAULT_NIGHT_ELEVATION};

/// Sun elevations, in degrees, that bound a transition: full day values at or above
/// `day`, full night values at or below `night`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ElevationBand {
    pub day: f64,
    pub night: f64,
}

impl Default for ElevationBand {
    fn default() -> Self {
        Self {
            day: DEFAULT_DAY_ELEVATION,
            night: DEFAULT_NIGHT_ELEVATION,
        }
    }
}

/// Solar timing for one location and date, in the location's timezone.
#[derive(Debug, Clone)]
pub struct SolarTimes {
    pub band: ElevationBand,
    pub sunset_time: NaiveTime,
    pub sunrise_time: NaiveTime,
    pub sunset_duration: Duration,
    pub sunrise_duration: Duration,
    pub sunset_start: NaiveTime,
    pub sunset_end: NaiveTime,
    pub sunrise_start: NaiveTime,
    pub sunrise_end: NaiveTime,
    pub civil_dawn: NaiveTime,
    pub civil_dusk: NaiveTime,
    pub golden_hour_start: NaiveTime,
    pub golden_hour_end: NaiveTime,
    pub city_timezone: chrono_tz::Tz,
    pub used_extreme_latitude_fallback: bool,
    pub fallback_duration_minutes: u32,
}

/// Timezone for the given coordinates, from tzf-rs boundary data.
///
/// Falls back to the `TZ` environment variable, then UTC, if detection fails.
pub fn determine_timezone(latitude: f64, longitude: f64) -> chrono_tz::Tz {
    use chrono_tz::Tz;
    use std::sync::OnceLock;
    use tzf_rs::EmbeddedFinder;

    static FINDER: OnceLock<EmbeddedFinder> = OnceLock::new();
    let finder = FINDER.get_or_init(EmbeddedFinder::new);
    let tz_name = finder.get_tz_name(longitude, latitude);

    match tz_name.parse::<Tz>() {
        Ok(tz) => tz,
        Err(_) => match std::env::var("TZ") {
            Ok(tz_str) => tz_str.parse().unwrap_or(Tz::UTC),
            Err(_) => Tz::UTC,
        },
    }
}

/// Solar times for the given coordinates and date, in the location's timezone.
///
/// Handles extreme latitudes by falling back to seasonal durations when the
/// astronomical calculation produces an invalid result.
pub fn calculate_solar_times(
    latitude: f64,
    longitude: f64,
    date: NaiveDate,
    band: ElevationBand,
) -> Result<SolarTimes, anyhow::Error> {
    use sunrise::{Coordinates, DawnType, SolarDay, SolarEvent};
    let city_tz = determine_timezone(latitude, longitude);

    let coord = Coordinates::new(latitude, longitude).ok_or_else(|| {
        anyhow::anyhow!("Invalid coordinates: lat={}, lon={}", latitude, longitude)
    })?;

    let solar_day = SolarDay::new(coord, date);
    let sunset_utc = solar_day.event_time(SolarEvent::Sunset);
    let sunrise_utc = solar_day.event_time(SolarEvent::Sunrise);
    let civil_dusk_utc = solar_day.event_time(SolarEvent::Dusk(DawnType::Civil));
    let civil_dawn_utc = solar_day.event_time(SolarEvent::Dawn(DawnType::Civil));

    let solar_event_missing = sunset_utc.is_none()
        || sunrise_utc.is_none()
        || civil_dusk_utc.is_none()
        || civil_dawn_utc.is_none();

    let local_time = |utc: chrono::DateTime<chrono::Utc>| utc.with_timezone(&city_tz).time();

    let sunset_time = sunset_utc
        .map(local_time)
        .unwrap_or_else(|| NaiveTime::from_hms_opt(19, 0, 0).unwrap());
    let sunrise_time = sunrise_utc
        .map(local_time)
        .unwrap_or_else(|| NaiveTime::from_hms_opt(6, 0, 0).unwrap());
    let civil_dusk = civil_dusk_utc
        .map(local_time)
        .unwrap_or_else(|| NaiveTime::from_hms_opt(19, 30, 0).unwrap());
    let civil_dawn = civil_dawn_utc
        .map(local_time)
        .unwrap_or_else(|| NaiveTime::from_hms_opt(5, 30, 0).unwrap());

    let sunset_to_civil_dusk_duration = if civil_dusk > sunset_time {
        civil_dusk.signed_duration_since(sunset_time)
    } else {
        // Civil dusk can precede sunset at extreme latitudes.
        chrono::Duration::zero()
    };

    let civil_dawn_to_sunrise_duration = if sunrise_time > civil_dawn {
        sunrise_time.signed_duration_since(civil_dawn)
    } else {
        // Sunrise can precede civil dawn at extreme latitudes.
        chrono::Duration::zero()
    };

    let abs_latitude = latitude.abs();
    let is_extreme_latitude = abs_latitude > 55.0;

    let solar_calculation_failed = {
        let preliminary_golden_hour_start = sunset_time - sunset_to_civil_dusk_duration;
        let preliminary_golden_hour_end = sunrise_time + civil_dawn_to_sunrise_duration;

        let duration_invalid = sunset_to_civil_dusk_duration.num_minutes() < 5
            || sunset_to_civil_dusk_duration.num_minutes() > 300
            || civil_dawn_to_sunrise_duration.num_minutes() < 5
            || civil_dawn_to_sunrise_duration.num_minutes() > 300;

        let sunset_sequence_invalid = {
            let golden_hour_after_sunset = preliminary_golden_hour_start >= sunset_time;
            let civil_dusk_before_sunset = civil_dusk <= sunset_time;
            golden_hour_after_sunset || civil_dusk_before_sunset
        };

        let sunrise_sequence_invalid = {
            let golden_hour_before_sunrise = preliminary_golden_hour_end <= sunrise_time;
            let civil_dawn_after_sunrise = civil_dawn >= sunrise_time;
            golden_hour_before_sunrise || civil_dawn_after_sunrise
        };

        let identical_times = sunset_time == preliminary_golden_hour_start
            || sunrise_time == preliminary_golden_hour_end
            || sunset_time == civil_dusk
            || sunrise_time == civil_dawn
            || preliminary_golden_hour_start == civil_dusk
            || preliminary_golden_hour_end == civil_dawn;

        let impossible_cycle = {
            civil_dusk < civil_dawn
                && (civil_dusk
                    .signed_duration_since(civil_dawn)
                    .num_hours()
                    .abs()
                    < 12)
        };

        duration_invalid
            || sunset_sequence_invalid
            || sunrise_sequence_invalid
            || identical_times
            || impossible_cycle
            || solar_event_missing
    };

    let (used_fallback, fallback_minutes) = if is_extreme_latitude && solar_calculation_failed {
        let day_of_year = date.ordinal();

        let is_summer = if latitude > 0.0 {
            // Northern hemisphere: summer solstice around day 172 (June 21)
            // Extended range accounts for long polar day period
            (120..=240).contains(&day_of_year)
        } else {
            // Southern hemisphere: summer solstice around day 355 (December 21)
            // Inverted logic: summer when northern hemisphere is in winter
            !(60..=300).contains(&day_of_year)
        };

        let minutes = if is_summer { 25 } else { 45 };
        (true, minutes)
    } else {
        (false, 30)
    };

    // The fallback duration spans the default 12 degree band. Otherwise civil twilight
    // gives the time the sun takes to cover 6 degrees.
    let (sunset_span, sunrise_span, span_degrees) = if used_fallback {
        let fallback_duration = chrono::Duration::minutes(fallback_minutes as i64);
        (fallback_duration, fallback_duration, 12.0)
    } else {
        (
            sunset_to_civil_dusk_duration,
            civil_dawn_to_sunrise_duration,
            6.0,
        )
    };
    let time_to_cover = |span: chrono::Duration, degrees: f64| {
        let millis = span.num_milliseconds() as f64 * degrees / span_degrees;
        chrono::Duration::milliseconds(millis.round() as i64)
    };
    let window_duration = |span: chrono::Duration| {
        let millis = time_to_cover(span, band.day - band.night).num_milliseconds();
        Duration::from_millis(millis.max(0) as u64)
    };

    let sunset_start = sunset_time - time_to_cover(sunset_span, band.day);
    let sunset_end = sunset_time - time_to_cover(sunset_span, band.night);
    let sunset_duration = window_duration(sunset_span);

    let sunrise_start = sunrise_time + time_to_cover(sunrise_span, band.night);
    let sunrise_end = sunrise_time + time_to_cover(sunrise_span, band.day);
    let sunrise_duration = window_duration(sunrise_span);

    let golden_hour_start = if used_fallback {
        sunset_time - chrono::Duration::minutes(fallback_minutes as i64 / 2)
    } else {
        sunset_time - sunset_to_civil_dusk_duration
    };

    let golden_hour_end = if used_fallback {
        sunrise_time + chrono::Duration::minutes(fallback_minutes as i64 / 2)
    } else {
        sunrise_time + civil_dawn_to_sunrise_duration
    };

    let (civil_dusk_corrected, civil_dawn_corrected) = if used_fallback {
        let civil_twilight_fraction = 0.6;
        let fallback_civil_duration =
            chrono::Duration::minutes((fallback_minutes as f64 * civil_twilight_fraction) as i64);

        let civil_dusk_fallback = sunset_time + fallback_civil_duration;
        let civil_dawn_fallback = sunrise_time - fallback_civil_duration;

        (civil_dusk_fallback, civil_dawn_fallback)
    } else {
        (civil_dusk, civil_dawn)
    };

    Ok(SolarTimes {
        band,
        sunset_time,
        sunrise_time,
        sunset_duration,
        sunrise_duration,
        sunset_start,
        sunset_end,
        sunrise_start,
        sunrise_end,
        civil_dawn: civil_dawn_corrected,
        civil_dusk: civil_dusk_corrected,
        golden_hour_start,
        golden_hour_end,
        city_timezone: city_tz,
        used_extreme_latitude_fallback: used_fallback,
        fallback_duration_minutes: fallback_minutes,
    })
}

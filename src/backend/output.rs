//! Per-output color encoding through wp-color-management-v1.
//!
//! A gamma table or CTM is applied after the compositor has encoded the frame with the
//! output's transfer function, so its correct values depend on that transfer function and
//! on the output's primaries. Both are part of the image description requested through the
//! output's `wp_color_management_output_v1`.
//!
//! The protocol objects are assigned to a separate event queue on the backend's connection.
//! After [`OutputColors::new`] their events are dispatched only by
//! [`OutputColors::settle`] and [`OutputColors::refresh`].
//!
//! If the compositor does not advertise the protocol, every output is treated as sRGB.

use std::collections::HashMap;

use wayland_client::backend::ObjectId;
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum,
    protocol::{wl_output::WlOutput, wl_registry::WlRegistry},
};
use wayland_protocols::wp::color_management::v1::client::{
    wp_color_management_output_v1::{Event as OutputEvent, WpColorManagementOutputV1},
    wp_color_manager_v1::{TransferFunction as NamedTf, WpColorManagerV1},
    wp_image_description_info_v1::{Event as InfoEvent, WpImageDescriptionInfoV1},
    wp_image_description_v1::{Event as DescriptionEvent, WpImageDescriptionV1},
};

use super::color::Xy;

/// Maximum version of `wp_color_manager_v1` to bind. Version 2 replaces the `ready` event
/// of `wp_image_description_v1` with `ready2`. This module only handles `ready`.
const MANAGER_VERSION: u32 = 1;

const SETTLE_ROUNDTRIPS: usize = 10;

/// CIE 1931 xy chromaticities of red, green, blue, and the white point, in that order.
pub type Primaries = [Xy; 4];

#[rustfmt::skip]
pub const PRIMARIES_REC709: Primaries = [
    [0.64,   0.33  ],
    [0.30,   0.60  ],
    [0.15,   0.06  ],
    [0.3127, 0.3290],
];

#[rustfmt::skip]
pub const PRIMARIES_BT2020: Primaries = [
    [0.708,  0.292 ],
    [0.170,  0.797 ],
    [0.131,  0.046 ],
    [0.3127, 0.3290],
];

/// Transfer function of the encoded values a gamma table or CTM is applied to.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Transfer {
    /// sRGB and the transfer functions treated as sRGB. These are BT.1886, gamma 2.2,
    /// gamma 2.8, ST 240, ST 428, extended sRGB, and compound power 2.4.
    Srgb,
    /// SMPTE ST 2084 perceptual quantizer (PQ).
    Pq,
    /// Protocol enum value of any other named transfer function.
    Unsupported(u32),
}

/// Color encoding of one output as reported by the compositor.
///
/// `primaries` are the primaries of the encoded signal. Their gamut can exceed that of the
/// display. `peak_luminance` is the maximum target luminance in cd/m^2. Each is `None` when
/// the compositor did not report it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OutputColor {
    pub transfer: Transfer,
    pub primaries: Option<Primaries>,
    pub peak_luminance: Option<f64>,
}

impl Default for OutputColor {
    fn default() -> Self {
        Self {
            transfer: Transfer::Srgb,
            primaries: None,
            peak_luminance: None,
        }
    }
}

impl OutputColor {
    pub fn summary(&self) -> String {
        let mut summary = match self.transfer {
            Transfer::Srgb => "sRGB".to_string(),
            Transfer::Pq => "PQ".to_string(),
            Transfer::Unsupported(tf) => format!("unsupported transfer function {tf}"),
        };
        if let Some(primaries) = &self.primaries {
            let name = if primaries_match(primaries, &PRIMARIES_REC709) {
                "Rec.709"
            } else if primaries_match(primaries, &PRIMARIES_BT2020) {
                "BT.2020"
            } else {
                "custom"
            };
            summary.push_str(&format!(", {name} primaries"));
        }
        if let Some(peak) = self.peak_luminance {
            summary.push_str(&format!(", peak {peak:.0} cd/m^2"));
        }
        summary
    }
}

struct Entry {
    output: WlOutput,
    cm_output: WpColorManagementOutputV1,
    color: OutputColor,
    building: OutputColor,
    changed: bool,
}

struct State {
    manager: Option<WpColorManagerV1>,
    entries: HashMap<ObjectId, Entry>,
    pending: usize,
    debug_enabled: bool,
}

impl State {
    fn finish_query(&mut self) {
        self.pending = self.pending.saturating_sub(1);
    }

    fn query(&mut self, id: &ObjectId, qh: &QueueHandle<Self>) {
        if let Some(entry) = self.entries.get_mut(id) {
            entry.building = OutputColor::default();
            entry
                .cm_output
                .get_image_description(qh, entry.output.clone());
            self.pending += 1;
        }
    }
}

/// Color encodings of the outputs passed to [`OutputColors::sync`].
pub struct OutputColors {
    queue: EventQueue<State>,
    state: State,
}

impl OutputColors {
    /// Bind `wp_color_manager_v1` on a new event queue if the compositor advertises it.
    pub fn new(connection: &Connection, debug_enabled: bool) -> Self {
        let mut queue = connection.new_event_queue();
        let mut state = State {
            manager: None,
            entries: HashMap::new(),
            pending: 0,
            debug_enabled,
        };
        let _registry = connection.display().get_registry(&queue.handle(), ());
        let _ = queue.roundtrip(&mut state);

        if debug_enabled && state.manager.is_none() {
            log_debug!("No wp-color-management-v1 support, every output is treated as sRGB");
        }

        Self { queue, state }
    }

    /// Whether the compositor advertises wp-color-management-v1.
    pub fn available(&self) -> bool {
        self.state.manager.is_some()
    }

    /// Request the image description of each untracked output and remove tracked outputs
    /// that are absent from `outputs`.
    pub fn sync<'a>(&mut self, outputs: impl IntoIterator<Item = &'a WlOutput>) {
        let Some(manager) = self.state.manager.clone() else {
            return;
        };
        let qh = self.queue.handle();

        let mut present = Vec::new();
        for output in outputs {
            let id = output.id();
            if !self.state.entries.contains_key(&id) {
                let cm_output = manager.get_output(output, &qh, output.clone());
                self.state.entries.insert(
                    id.clone(),
                    Entry {
                        output: output.clone(),
                        cm_output,
                        color: OutputColor::default(),
                        building: OutputColor::default(),
                        changed: false,
                    },
                );
                self.state.query(&id, &qh);
            }
            present.push(id);
        }

        self.state.entries.retain(|id, entry| {
            if present.contains(id) {
                true
            } else {
                entry.cm_output.destroy();
                false
            }
        });
    }

    /// Perform up to `SETTLE_ROUNDTRIPS` roundtrips until no query is pending. An output
    /// whose query is still pending at the limit retains its previous description.
    pub fn settle(&mut self) {
        for _ in 0..SETTLE_ROUNDTRIPS {
            if self.state.pending == 0 {
                return;
            }
            if self.queue.roundtrip(&mut self.state).is_err() {
                return;
            }
        }
        if self.state.pending > 0 {
            if self.state.debug_enabled {
                log_debug!(
                    "{} image description queries still pending after {SETTLE_ROUNDTRIPS} roundtrips",
                    self.state.pending
                );
            }
            self.state.pending = 0;
        }
    }

    /// Dispatch the pending events of the event queue and complete the queries started by
    /// `image_description_changed`.
    pub fn refresh(&mut self) {
        let _ = self.queue.dispatch_pending(&mut self.state);
        if self.state.pending > 0 {
            self.settle();
        }
    }

    /// The output's color encoding or the sRGB default if none was received.
    pub fn color(&self, output: &WlOutput) -> OutputColor {
        self.state
            .entries
            .get(&output.id())
            .map(|entry| entry.color)
            .unwrap_or_default()
    }

    /// Outputs whose color encoding changed since the last call.
    pub fn take_changed(&mut self) -> Vec<WlOutput> {
        self.state
            .entries
            .values_mut()
            .filter_map(|entry| std::mem::take(&mut entry.changed).then(|| entry.output.clone()))
            .collect()
    }
}

impl Dispatch<WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: <WlRegistry as Proxy>::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        use wayland_client::protocol::wl_registry::Event;

        if let Event::Global {
            name,
            interface,
            version,
        } = event
            && interface == "wp_color_manager_v1"
        {
            let manager =
                registry.bind::<WpColorManagerV1, _, _>(name, version.min(MANAGER_VERSION), qh, ());
            state.manager = Some(manager);
        }
    }
}

impl Dispatch<WpColorManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &WpColorManagerV1,
        _: <WpColorManagerV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpColorManagementOutputV1, WlOutput> for State {
    fn event(
        state: &mut Self,
        _: &WpColorManagementOutputV1,
        event: OutputEvent,
        output: &WlOutput,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let OutputEvent::ImageDescriptionChanged = event {
            if state.debug_enabled {
                log_debug!(
                    "Received image_description_changed. Requesting the new image description"
                );
            }
            state.query(&output.id(), qh);
        }
    }
}

impl Dispatch<WpImageDescriptionV1, WlOutput> for State {
    fn event(
        state: &mut Self,
        description: &WpImageDescriptionV1,
        event: DescriptionEvent,
        output: &WlOutput,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            DescriptionEvent::Ready { .. } => {
                description.get_information(qh, output.clone());
                description.destroy();
            }
            DescriptionEvent::Failed { cause, msg } => {
                if state.debug_enabled {
                    log_debug!("An output's image description failed ({cause:?}): {msg}");
                }
                state.finish_query();
                description.destroy();
            }
            _ => {}
        }
    }
}

impl Dispatch<WpImageDescriptionInfoV1, WlOutput> for State {
    fn event(
        state: &mut Self,
        _: &WpImageDescriptionInfoV1,
        event: InfoEvent,
        output: &WlOutput,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(entry) = state.entries.get_mut(&output.id()) else {
            if let InfoEvent::Done = event {
                state.finish_query();
            }
            return;
        };

        match event {
            InfoEvent::TfNamed { tf } => {
                entry.building.transfer = transfer_from_named(tf);
            }
            InfoEvent::Primaries {
                r_x,
                r_y,
                g_x,
                g_y,
                b_x,
                b_y,
                w_x,
                w_y,
            } => {
                entry.building.primaries = Some(
                    [[r_x, r_y], [g_x, g_y], [b_x, b_y], [w_x, w_y]]
                        .map(|xy| xy.map(|value| f64::from(value) / 1e6)),
                );
            }
            InfoEvent::TargetLuminance { max_lum, .. } => {
                entry.building.peak_luminance = (max_lum > 0).then(|| f64::from(max_lum));
            }
            InfoEvent::Done => {
                if entry.building != entry.color {
                    entry.color = entry.building;
                    entry.changed = true;
                }
                state.finish_query();
            }
            _ => {}
        }
    }
}

fn transfer_from_named(tf: WEnum<NamedTf>) -> Transfer {
    match tf {
        WEnum::Value(
            NamedTf::Bt1886
            | NamedTf::Gamma22
            | NamedTf::Gamma28
            | NamedTf::St240
            | NamedTf::Srgb
            | NamedTf::ExtSrgb
            | NamedTf::St428
            | NamedTf::CompoundPower24,
        ) => Transfer::Srgb,
        WEnum::Value(NamedTf::St2084Pq) => Transfer::Pq,
        other => Transfer::Unsupported(u32::from(other)),
    }
}

/// Whether every coordinate agrees within 1e-4.
pub fn primaries_match(a: &Primaries, b: &Primaries) -> bool {
    a.as_flattened()
        .iter()
        .zip(b.as_flattened())
        .all(|(x, y)| (x - y).abs() < 1e-4)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_transfer_functions_map_to_the_supported_encodings() {
        for tf in [
            NamedTf::Bt1886,
            NamedTf::Gamma22,
            NamedTf::Gamma28,
            NamedTf::St240,
            NamedTf::Srgb,
            NamedTf::ExtSrgb,
            NamedTf::St428,
            NamedTf::CompoundPower24,
        ] {
            assert_eq!(transfer_from_named(WEnum::Value(tf)), Transfer::Srgb);
        }

        assert_eq!(
            transfer_from_named(WEnum::Value(NamedTf::St2084Pq)),
            Transfer::Pq
        );

        for tf in [
            NamedTf::ExtLinear,
            NamedTf::Log100,
            NamedTf::Log316,
            NamedTf::Xvycc,
            NamedTf::Hlg,
        ] {
            assert_eq!(
                transfer_from_named(WEnum::Value(tf)),
                Transfer::Unsupported(tf.into())
            );
        }

        assert_eq!(
            transfer_from_named(WEnum::Unknown(999)),
            Transfer::Unsupported(999)
        );
    }

    #[test]
    fn summary_names_known_primaries() {
        let mut color = OutputColor {
            transfer: Transfer::Pq,
            primaries: Some(PRIMARIES_BT2020),
            peak_luminance: Some(400.0),
        };
        assert_eq!(color.summary(), "PQ, BT.2020 primaries, peak 400 cd/m^2");

        color.primaries = Some(PRIMARIES_REC709);
        assert_eq!(color.summary(), "PQ, Rec.709 primaries, peak 400 cd/m^2");

        color.primaries = Some([
            [0.6514, 0.3320],
            [0.3066, 0.6309],
            [0.1504, 0.0596],
            [0.3135, 0.3291],
        ]);
        assert_eq!(color.summary(), "PQ, custom primaries, peak 400 cd/m^2");

        assert_eq!(OutputColor::default().summary(), "sRGB");
    }
}

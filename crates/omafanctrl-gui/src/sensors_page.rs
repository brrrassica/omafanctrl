//! The Sensors page: enable/disable and rename each sensor.
//!
//! The page is flat — one [`adw::EntryRow`] per sensor, with the sensor name as
//! the title, the display name as the editable text, and an enable switch as a
//! suffix — matching the flat row style of the dashboard.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use omafanctrl_core::config::Config;
use omafanctrl_core::dbus::{SensorState, State};
use omafanctrl_core::engine::{sensor_display_name, sensor_sequence};

use crate::state::{AppState, sensor_is_ignored, set_sensor_ignored};

/// The Sensors page.
pub struct SensorsPage {
    root: adw::PreferencesPage,
    group: adw::PreferencesGroup,
    /// Rows currently added to `group`, so they can be removed on rebuild.
    rows: RefCell<Vec<gtk::Widget>>,
    /// The config last rendered into the rows, so an unchanged config echo
    /// can skip all row updates and a changed one can be diffed against the
    /// previously rendered values instead of the widgets' live state.
    rendered_config: RefCell<Option<Config>>,
    state: AppState,
    known: Rc<RefCell<Vec<(String, u8)>>>,
    /// Suppresses switch notifications while `sync_rows` updates switch
    /// states, so a remote change does not round-trip back as an edit.
    updating: Rc<Cell<bool>>,
}

impl SensorsPage {
    /// Build the page.
    pub fn new(state: &AppState) -> Self {
        let root = adw::PreferencesPage::new();
        let group = adw::PreferencesGroup::new();
        group.set_title("Sensors");
        group.set_description(Some(
            "Toggle a sensor to include it in the smart-mode maximum, and edit its display name.",
        ));
        root.add(&group);
        Self {
            root,
            group,
            rows: RefCell::new(Vec::new()),
            rendered_config: RefCell::new(None),
            state: state.clone(),
            known: Rc::new(RefCell::new(Vec::new())),
            updating: Rc::new(Cell::new(false)),
        }
    }

    /// The underlying widget.
    pub fn widget(&self) -> &adw::PreferencesPage {
        &self.root
    }

    /// Apply a state snapshot.
    pub fn apply_state(&self, state: &State) {
        let mut sensors: Vec<(String, u8)> = state
            .temperatures
            .iter()
            .map(|sensor| (sensor.name.clone(), sensor.offset))
            .collect();
        sensors.sort();
        sensors.dedup();
        if sensors.is_empty() || *self.known.borrow() == sensors {
            return;
        }
        *self.known.borrow_mut() = sensors.clone();
        self.rebuild_rows(&sensors);
    }

    /// Rebuild the rows for the given sensors.
    fn rebuild_rows(&self, sensors: &[(String, u8)]) {
        for row in self.rows.borrow_mut().drain(..) {
            self.group.remove(&row);
        }
        let config = self.state.config.borrow().clone();
        for (name, offset) in sensors {
            let sensor = SensorState {
                name: name.clone(),
                offset: *offset,
                celsius: 0,
            };
            let ignored = sensor_is_ignored(config.as_ref(), &sensor);

            let row = adw::EntryRow::builder()
                .title(sensor_display_name(*offset))
                .build();
            let sequence = sensor_sequence(*offset);
            if let Some(config) = &config {
                let display = config.sensors.names.get(&sequence).or_else(|| {
                    config
                        .sensors
                        .names
                        .values()
                        .find(|display| display.as_str() == name.as_str())
                });
                if let Some(display) = display {
                    row.set_text(display);
                }
            }

            // Enable/disable switch as a suffix.
            let switch = gtk::Switch::new();
            switch.set_active(!ignored);
            switch.set_valign(gtk::Align::Center);
            switch.set_tooltip_text(Some("Include this sensor in the smart-mode maximum"));
            row.add_suffix(&switch);

            let state_for_switch = self.state.clone();
            let updating_for_switch = Rc::clone(&self.updating);
            let sensor_for_switch = sensor.clone();
            switch.connect_active_notify(move |switch| {
                if updating_for_switch.get() {
                    return;
                }
                let config = state_for_switch.config.borrow().clone();
                if let Some(mut config) = config {
                    // An active switch means "enabled", i.e. not ignored. This
                    // removes both the name and `x<hex>` offset entries.
                    set_sensor_ignored(&mut config, &sensor_for_switch, !switch.is_active());
                    state_for_switch.set_config(&config);
                }
            });

            let state_for_entry = self.state.clone();
            let name_for_entry = name.clone();
            let offset_for_entry = *offset;
            row.connect_apply(move |row| {
                let config = state_for_entry.config.borrow().clone();
                if let Some(mut config) = config {
                    // `;`, `#`, and `//` would be parsed as inline comments on
                    // reload, silently truncating the name; keep the stored
                    // value trimmed so validation never sees stray whitespace.
                    let display = row.text().trim().to_string();
                    if display.contains([';', '#', '\n', '\r']) || display.contains("//") {
                        state_for_entry.toast(
                            "Names cannot contain ; # // or newlines (they would corrupt the config file)",
                        );
                        return;
                    }                    // SensorName entries are keyed by the sensor's stable
                    // sequence, never by the editable display text, so a rename
                    // survives the next rebuild.
                    let sequence = sensor_sequence(offset_for_entry);
                    config.sensors.names.retain(|key, value| {
                        *key == sequence || value.as_str() != name_for_entry.as_str()
                    });
                    if display.is_empty() {
                        config.sensors.names.remove(&sequence);
                    } else {
                        config.sensors.names.insert(sequence, display);
                    }
                    state_for_entry.set_config(&config);
                }
            });

            self.group.add(&row);
            self.rows.borrow_mut().push(row.upcast());
        }
    }

    /// Rebuild the rows when the configuration changes, so the switches reflect
    /// the current `IgnoreSensors` and `SensorName` values even when the sensor
    /// set has not changed (including the initial State-before-Config update).
    ///
    /// An unchanged config echo returns early, and a changed config is diffed
    /// against the previously rendered config and applied to the rows in
    /// place: rebuilding here would destroy the very `EntryRow` the user is
    /// typing in (focus, cursor position, in-progress text), the same churn
    /// `CurvePage` was fixed for. A full rebuild is only needed when the
    /// sensor set itself changed, which `apply_state` already handles.
    pub fn apply_config(&self, config: &Config) {
        let sensors = self.known.borrow().clone();
        if sensors.is_empty() {
            return;
        }
        let mut rendered = self.rendered_config.borrow_mut();
        if rendered.as_ref() == Some(config) {
            return;
        }
        let previous = rendered.take();
        *rendered = Some(config.clone());
        drop(rendered);
        self.sync_rows(previous.as_ref(), config, &sensors);
    }

    /// Apply config changes to the existing rows in place.
    ///
    /// `previous` is the config the rows were last rendered from (`None` on
    /// the first fill). A row's text is only overwritten when its display
    /// name changed *between configs* — never merely because the widget's
    /// live text differs — so a half-typed edit is never clobbered by an
    /// echo of an unrelated change. The same diff governs the switches, and
    /// they are updated under the `updating` guard so a remote change does
    /// not round-trip back through `set_config`.
    fn sync_rows(&self, previous: Option<&Config>, config: &Config, sensors: &[(String, u8)]) {
        self.updating.set(true);
        for (row, (name, offset)) in self.rows.borrow().iter().zip(sensors) {
            let Some(row) = row.downcast_ref::<adw::EntryRow>() else {
                continue;
            };
            if previous.map(|previous| row_texts_match(previous, config, name, *offset))
                != Some(true)
            {
                if let Some(display) = config_display_name(config, name, *offset) {
                    if row.text() != display.as_str() {
                        row.set_text(&display);
                    }
                }
            }
            let was_ignored = previous.is_some_and(|previous| {
                sensor_is_ignored(
                    Some(previous),
                    &SensorState {
                        name: name.clone(),
                        offset: *offset,
                        celsius: 0,
                    },
                )
            });
            let ignored = sensor_is_ignored(
                Some(config),
                &SensorState {
                    name: name.clone(),
                    offset: *offset,
                    celsius: 0,
                },
            );
            if previous.is_none() || was_ignored != ignored {
                // The enable switch is the row's (only) suffix.
                if let Some(switch) = row
                    .first_child()
                    .and_then(|child| child.next_sibling())
                    .and_then(|suffix| suffix.downcast::<gtk::Switch>().ok())
                {
                    switch.set_active(!ignored);
                }
            }
        }
        self.updating.set(false);
    }
}

/// The display name `config` prescribes for the sensor, or `None` when the
/// config does not override it (the row then keeps whatever the user sees).
fn config_display_name(config: &Config, name: &str, offset: u8) -> Option<String> {
    let sequence = sensor_sequence(offset);
    config
        .sensors
        .names
        .get(&sequence)
        .or_else(|| {
            config
                .sensors
                .names
                .values()
                .find(|display| display.as_str() == name)
        })
        .cloned()
}

/// Whether the sensor's display name differs between the two configs.
fn row_texts_match(previous: &Config, config: &Config, name: &str, offset: u8) -> bool {
    config_display_name(previous, name, offset) == config_display_name(config, name, offset)
}

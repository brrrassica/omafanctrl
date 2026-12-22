//! The Sensors page: enable/disable and rename each sensor.
//!
//! The page is flat — one [`adw::EntryRow`] per sensor, with the sensor name as
//! the title, the display name as the editable text, and an enable switch as a
//! suffix — matching the flat row style of the dashboard.

use std::cell::RefCell;
use std::collections::HashMap;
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
    /// Rows currently added to `group`, with their sensor offset and the text
    /// the rebuild applied, so they can be removed on rebuild and uncommitted
    /// edits can be detected.
    rows: RefCell<Vec<SensorRow>>,
    state: AppState,
    known: Rc<RefCell<Vec<(String, u8)>>>,
}

/// One built sensor row.
struct SensorRow {
    /// The sensor register offset the row was built for.
    offset: u8,
    /// The text the rebuild applied to the row (the stored config name, if
    /// any). Text differing from this on the next rebuild is an uncommitted
    /// in-progress edit and must survive the rebuild.
    applied_text: String,
    widget: gtk::Widget,
}

/// The text a rebuilt row should show.
///
/// A captured text differing from the previously applied text is an
/// uncommitted in-progress edit and wins over the freshly applied config
/// value; a captured text equal to the applied text means the row was idle,
/// so the fresh config value stands (daemon-side renames must show up).
fn preserved_text(applied: &str, captured: &str) -> Option<String> {
    (captured != applied).then(|| captured.to_string())
}

/// A row's in-progress editing state, captured before a rebuild.
struct RowEditState {
    /// The text the row was built with (the stored config name, if any).
    applied: String,
    /// The row's current text (possibly an uncommitted edit).
    text: String,
    /// Whether the row had the keyboard focus.
    focused: bool,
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
            state: state.clone(),
            known: Rc::new(RefCell::new(Vec::new())),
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
    ///
    /// Config updates arrive while the user may be typing (e.g. after
    /// toggling another sensor's switch, the daemon echoes the config), so
    /// each row's uncommitted text and focus are captured before the rows are
    /// removed and reapplied to the fresh ones.
    fn rebuild_rows(&self, sensors: &[(String, u8)]) {
        let mut in_progress: HashMap<u8, RowEditState> = HashMap::new();
        for row in self.rows.borrow_mut().drain(..) {
            if let Ok(entry) = row.widget.clone().downcast::<adw::EntryRow>() {
                in_progress.insert(
                    row.offset,
                    RowEditState {
                        applied: row.applied_text,
                        text: entry.text().to_string(),
                        focused: entry.has_focus(),
                    },
                );
            }
            self.group.remove(&row.widget);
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

            // Restore in-progress edits: uncommitted text survives config
            // refreshes, and the row being edited keeps the keyboard focus.
            // The comparison is against the text the *previous* rebuild
            // applied, so idle rows always show the fresh config value (and
            // daemon-side renames are never hidden).
            if let Some(edit) = in_progress.get(offset) {
                if let Some(text) = preserved_text(&edit.applied, &edit.text) {
                    row.set_text(&text);
                }
                if edit.focused {
                    row.grab_focus();
                }
            }
            // The text this rebuild leaves on the row: the next rebuild
            // compares against it to detect uncommitted edits.
            let applied_text = row.text().to_string();

            // Enable/disable switch as a suffix.
            let switch = gtk::Switch::new();
            switch.set_active(!ignored);
            switch.set_valign(gtk::Align::Center);
            switch.set_tooltip_text(Some("Include this sensor in the smart-mode maximum"));
            row.add_suffix(&switch);

            let state_for_switch = self.state.clone();
            let sensor_for_switch = sensor.clone();
            switch.connect_active_notify(move |switch| {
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
            self.rows.borrow_mut().push(SensorRow {
                offset: *offset,
                applied_text,
                widget: row.upcast(),
            });
        }
    }

    /// Rebuild the rows when the configuration changes, so the switches reflect
    /// the current `IgnoreSensors` and `SensorName` values even when the sensor
    /// set has not changed (including the initial State-before-Config update).
    pub fn apply_config(&self, _config: &Config) {
        let sensors = self.known.borrow().clone();
        if sensors.is_empty() {
            return;
        }
        self.rebuild_rows(&sensors);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_rows_show_the_fresh_config_value() {
        // The row was not being edited: a daemon-side rename must show up.
        assert_eq!(preserved_text("cpu", "cpu"), None);
        assert_eq!(preserved_text("", ""), None);
        // An empty captured text where a name was applied is still an edit
        // (the user cleared the field).
        assert_eq!(preserved_text("cpu", ""), Some(String::new()));
        // Typed text on a row that had no stored name is an in-progress edit.
        assert_eq!(preserved_text("", "cpu"), Some("cpu".to_string()));
    }

    #[test]
    fn in_progress_edits_win_over_the_config_value() {
        assert_eq!(
            preserved_text("cpu", "cpu2"),
            Some("cpu2".to_string()),
            "uncommitted typed text must survive the rebuild"
        );
        assert_eq!(
            preserved_text("", "x"),
            Some("x".to_string()),
            "typed text on a previously unnamed row must survive"
        );
    }
}

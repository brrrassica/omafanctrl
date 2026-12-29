//! The Smart Curve page: a draggable curve plus precise threshold editors.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use omafanctrl_core::config::{Config, SmartLevel, SmartMode};
use omafanctrl_core::dbus::State;
use omafanctrl_core::ec::TEMP_MAX_C;
use omafanctrl_core::engine::preferred_smart_slot;

use crate::curve::CurveEditor;
use crate::state::AppState;

/// The smart slot the curve page edits: the one the engine actually uses.
///
/// The daemon selects the curve via [`preferred_smart_slot`] of
/// `[General] Active` (1 = Smart 1, 2 = Smart 2), falling back to slot 1 and
/// then to the first available smart mode — the same chain
/// `EnginePolicy::from_config` uses. Editing and display must use the same
/// selection, otherwise edits would silently mutate an unused curve.
fn target_slot(config: &Config) -> u8 {
    let preferred = preferred_smart_slot(config.general.active);
    config
        .smart_modes
        .iter()
        .find(|mode| mode.slot == preferred)
        .or_else(|| config.smart_modes.iter().find(|mode| mode.slot == 1))
        .or_else(|| config.smart_modes.first())
        .map(|mode| mode.slot)
        .unwrap_or(1)
}

/// The Smart Curve page.
pub struct CurvePage {
    root: adw::PreferencesPage,
    editor_group: adw::PreferencesGroup,
    editor: CurveEditor,
    levels_group: adw::PreferencesGroup,
    /// Rows currently added to `levels_group`, so they can be removed on rebuild.
    level_rows: RefCell<Vec<gtk::Widget>>,
    /// The thresholds currently rendered in `level_rows`, so an unchanged
    /// config echo can skip the rebuild instead of destroying the row the
    /// user is editing.
    rendered_levels: RefCell<Vec<SmartLevel>>,
    state: AppState,
    updating: Rc<Cell<bool>>,
}

impl CurvePage {
    /// Build the page.
    pub fn new(state: &AppState) -> Self {
        let root = adw::PreferencesPage::new();
        let updating = Rc::new(Cell::new(false));

        let editor_group = adw::PreferencesGroup::new();
        editor_group.set_title("Smart curve");
        editor_group.set_description(Some(
            "Drag a point to change its temperature and fan level.",
        ));
        let editor = CurveEditor::new();
        editor_group.add(editor.widget());

        let levels_group = adw::PreferencesGroup::new();
        levels_group.set_title("Thresholds");

        root.add(&editor_group);
        root.add(&levels_group);

        let state_for_editor = state.clone();
        editor.connect_changed(move |levels| {
            let config = state_for_editor.config.borrow().clone();
            if let Some(mut config) = config {
                let slot = target_slot(&config);
                match config.smart_modes.iter_mut().find(|mode| mode.slot == slot) {
                    Some(mode) => mode.levels = levels,
                    None => config.smart_modes.push(SmartMode {
                        slot,
                        label: None,
                        levels,
                        extra: Default::default(),
                    }),
                }
                state_for_editor.set_config(&config);
            }
        });

        Self {
            root,
            editor_group,
            editor,
            levels_group,
            level_rows: RefCell::new(Vec::new()),
            rendered_levels: RefCell::new(Vec::new()),
            state: state.clone(),
            updating,
        }
    }

    /// The underlying widget.
    pub fn widget(&self) -> &adw::PreferencesPage {
        &self.root
    }

    /// Apply a configuration.
    ///
    /// The displayed and edited curve is the slot the engine actually uses
    /// (`preferred_smart_slot` of `[General] Active`, falling back to slot 1).
    ///
    /// Echoes of the user's own edits round-trip through the daemon and land
    /// here as `Update::Config`; rebuilding the threshold rows then would
    /// destroy the very row being edited (focus, open dropdowns, in-progress
    /// drags), so skip the rebuild when the thresholds are unchanged and
    /// update the affected row in place otherwise.
    pub fn apply_config(&self, config: &Config) {
        let slot = target_slot(config);
        self.editor_group
            .set_title(&format!("Smart curve (Smart {slot})"));
        let levels = config
            .smart_modes
            .iter()
            .find(|mode| mode.slot == slot)
            .map(|mode| mode.levels.clone())
            .unwrap_or_default();

        if levels.is_empty() {
            self.rebuild_levels(&levels);
        } else if levels.len() == self.level_rows.borrow().len() {
            // Same threshold count: refresh rows in place. Rows whose value
            // did not change are left completely untouched, so focus and any
            // in-progress interaction survive the echo.
            self.sync_levels(&levels);
        } else {
            self.rebuild_levels(&levels);
        }
        self.editor.set_levels(levels);
    }

    /// Rebuild the threshold rows from scratch.
    ///
    /// This destroys and recreates every `SpinRow`, losing focus and any
    /// in-progress interaction; only call it when the row count changed (or
    /// on first fill), otherwise prefer [`Self::sync_levels`].
    fn rebuild_levels(&self, levels: &[SmartLevel]) {
        for row in self.level_rows.borrow_mut().drain(..) {
            self.levels_group.remove(&row);
        }
        for (index, level) in levels.iter().enumerate() {
            // 0 °C is never a valid threshold: `Config::validate` rejects any
            // level whose downward hysteresis is at or above its temperature.
            let adjustment =
                gtk::Adjustment::new(f64::from(level.temperature), 1.0, 127.0, 1.0, 5.0, 0.0);
            let row = adw::SpinRow::new(Some(&adjustment), 1.0, 0);
            row.set_title(&format!("Level {} temperature", index + 1));
            row.set_subtitle(&format!("fan level {}", level.fan_level));

            let state_for_row = self.state.clone();
            let updating = Rc::clone(&self.updating);
            row.connect_value_notify(move |row| {
                if updating.get() {
                    return;
                }
                let config = state_for_row.config.borrow().clone();
                if let Some(mut config) = config {
                    let slot = target_slot(&config);
                    if let Some(mode) = config.smart_modes.iter_mut().find(|mode| mode.slot == slot)
                    {
                        if index < mode.levels.len() {
                            // Keep the threshold strictly between its
                            // neighbours and within its own hysteresis
                            // constraints; otherwise `Config::validate`
                            // rejects the edit and the next refresh silently
                            // restores the old value.
                            let hysteresis_minimum = mode.levels[index]
                                .hyst_down
                                .saturating_add(1)
                                .max(1);
                            let hysteresis_maximum =
                                TEMP_MAX_C.saturating_sub(mode.levels[index].hyst_up);
                            let minimum = index.checked_sub(1).map_or(0, |previous| {
                                mode.levels[previous].temperature.saturating_add(1)
                            });
                            let minimum = minimum.max(hysteresis_minimum);
                            let maximum = mode
                                .levels
                                .get(index + 1)
                                .map_or(TEMP_MAX_C, |next| next.temperature.saturating_sub(1))
                                .min(hysteresis_maximum);
                            let maximum = maximum.max(minimum);
                            let temperature =
                                (row.value().round().clamp(0.0, f64::from(TEMP_MAX_C)) as u8)
                                    .clamp(minimum, maximum);
                            mode.levels[index].temperature = temperature;
                            if (row.value() - f64::from(temperature)).abs() > f64::EPSILON {
                                updating.set(true);
                                row.set_value(f64::from(temperature));
                                updating.set(false);
                            }
                        }
                    }
                    state_for_row.set_config(&config);
                }
            });
            self.levels_group.add(&row);
            self.level_rows.borrow_mut().push(row.upcast());
        }
        *self.rendered_levels.borrow_mut() = levels.to_vec();
    }

    /// Update the existing threshold rows in place.
    ///
    /// Only rows whose threshold actually changed get a guarded `set_value`;
    /// untouched rows keep their focus and in-progress entry state. Row
    /// titles/subtitles stay valid because the fan level of a threshold only
    /// changes through the curve editor, which pushes a full config that the
    /// next echo re-renders here.
    fn sync_levels(&self, levels: &[SmartLevel]) {
        let previous = std::mem::take(&mut *self.rendered_levels.borrow_mut());
        self.updating.set(true);
        for ((row, level), previous_level) in
            self.level_rows.borrow().iter().zip(levels).zip(&previous)
        {
            if previous_level == level {
                continue;
            }
            let row = row
                .clone()
                .downcast::<adw::SpinRow>()
                .expect("level rows are SpinRows");
            row.set_subtitle(&format!("fan level {}", level.fan_level));
            if (row.value() - f64::from(level.temperature)).abs() > f64::EPSILON {
                row.set_value(f64::from(level.temperature));
            }
        }
        self.updating.set(false);
        *self.rendered_levels.borrow_mut() = levels.to_vec();
    }

    /// Apply a state snapshot (unused).
    pub fn apply_state(&self, _state: &State) {}
}

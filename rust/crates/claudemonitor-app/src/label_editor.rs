//! The label editor of the Taskbar tab: what it shows, and what the pointer does in it.

use std::collections::BTreeMap;
use std::rc::Rc;

use chrono::{DateTime, Utc};
use claudemonitor_core::config::TaskbarConfig;
use claudemonitor_core::models::{ProviderId, Reading, TaskbarItem, ThemeMode};
use claudemonitor_core::view::{taskbar_item_text, taskbar_row_values};
use claudemonitor_win::d2d::D2dRenderer;
use claudemonitor_win::dpi::scale_for_dpi;
use claudemonitor_win::error::WinError;
use claudemonitor_win::label_art::provider_glyph_rgb;
use slint::{Image, Model, ModelRc, VecModel};

use crate::label_layout::{
    Area, CHIPS_X, EditorLayout, EditorSpec, LABEL_FONT_SIZE, LANE_PADDING, LabelTexts, Part,
    PartId, Rect, Step, Target,
};
use crate::settings_bridge::bitmap_to_slint_image;
use crate::{EditorCursor, EditorKey, EditorLook, EditorPart, EditorView, SettingsWindow};

/// Text of a value that the account does not have, or that did not arrive yet.
const NO_VALUE: &str = "–";
/// Text of a lane without values.
const EMPTY_LANE: &str = "Not in the label. Drop a value here to show it.";
/// Size of a provider icon in the preview.
const ICON_SIZE: i32 = 24;
/// Width of the editor before the window has a layout.
const FIRST_WIDTH: f32 = 700.0;
/// A pointer that moved less than this is a click and not a drag.
const DRAG_DISTANCE: f32 = 4.0;

/// The provider icons and the text sizes for one DPI.
struct LabelArt {
    dpi: u32,
    renderer: Option<D2dRenderer>,
    icons: BTreeMap<ProviderId, Image>,
}

impl LabelArt {
    /// Draw the icons for `dpi`. An icon that cannot be drawn stays empty.
    fn draw(dpi: u32) -> Self {
        let renderer = D2dRenderer::new()
            .inspect_err(|err| tracing::warn!(error = %err, "the label editor has no icons"))
            .ok();
        let icon = |provider| {
            let image = draw_icon(renderer.as_ref()?, provider, dpi);
            let image = image
                .inspect_err(|err| tracing::warn!(error = %err, "failed to draw a provider icon"));
            Some((provider, image.ok()?))
        };
        let icons = ProviderId::ALL.into_iter().filter_map(icon).collect();
        Self {
            dpi,
            renderer,
            icons,
        }
    }

    /// Return the icon of one provider.
    fn icon(&self, provider: ProviderId) -> Image {
        self.icons.get(&provider).cloned().unwrap_or_default()
    }

    /// Return the width of a text of the preview, or a guess when it cannot be measured.
    fn text_width(&self, text: &str) -> f32 {
        let measured = self
            .renderer
            .as_ref()
            .and_then(|renderer| renderer.ui_text_width(text, LABEL_FONT_SIZE).ok());
        measured.unwrap_or(text.chars().count() as f32 * LABEL_FONT_SIZE * 0.55)
    }
}

/// Draw one provider icon in the size of the editor.
fn draw_icon(renderer: &D2dRenderer, provider: ProviderId, dpi: u32) -> Result<Image, WinError> {
    let rgb = provider_glyph_rgb(provider, ThemeMode::Dark);
    let pixels = scale_for_dpi(ICON_SIZE, dpi).max(1) as u32;
    let bitmap = renderer.render_provider_glyph(provider, pixels, rgb)?;
    Ok(bitmap_to_slint_image(&bitmap.to_rgba_straight()))
}

/// What the editor shows: the layout with its edits, and the last good readings.
pub struct EditorInput<'a> {
    pub taskbar: &'a TaskbarConfig,
    /// The providers that the application tracks.
    pub tracked: Vec<ProviderId>,
    pub readings: &'a BTreeMap<ProviderId, Reading>,
    pub now: DateTime<Utc>,
}

/// Writes the texts of the editor from the readings.
struct ReadingTexts<'a> {
    readings: &'a BTreeMap<ProviderId, Reading>,
    now: DateTime<Utc>,
    art: &'a LabelArt,
}

impl LabelTexts for ReadingTexts<'_> {
    fn row(&self, provider: ProviderId, items: &[TaskbarItem]) -> Vec<(TaskbarItem, String)> {
        let reading = self.readings.get(&provider);
        let mut row = reading.map_or_else(Vec::new, |reading| {
            taskbar_row_values(reading, items, self.now)
        });
        if row.is_empty() {
            row.extend(items.iter().map(|&item| (item, NO_VALUE.to_string())));
        }
        row
    }

    fn value(&self, provider: ProviderId, item: TaskbarItem) -> String {
        let reading = self.readings.get(&provider);
        let text = reading.and_then(|reading| taskbar_item_text(reading, item, self.now));
        text.unwrap_or_else(|| NO_VALUE.to_string())
    }

    fn width(&self, text: &str) -> f32 {
        self.art.text_width(text)
    }
}

/// What the pointer holds from the press to the release.
struct Press {
    id: PartId,
    start: (f32, f32),
    now: (f32, f32),
    /// The pointer moved so far that this is a drag.
    is_dragging: bool,
}

/// The answer of the editor to a key.
pub struct KeyResult {
    /// The key did something here, so no other control gets it.
    pub is_used: bool,
    /// The new layout of the label, if it changed.
    pub changed: Option<TaskbarConfig>,
}

/// The state of the label editor that is not in the settings form.
pub struct LabelEditor {
    art: LabelArt,
    parts: Rc<VecModel<EditorPart>>,
    press: Option<Press>,
    /// The part below the pointer.
    pointed: Option<PartId>,
    /// The part of the lanes that the arrow keys move.
    selected: Option<PartId>,
}

impl LabelEditor {
    /// Make the editor and connect its parts to the window.
    pub fn new(window: &SettingsWindow, dpi: u32) -> Self {
        let parts = Rc::new(VecModel::default());
        window.set_label_parts(ModelRc::from(Rc::clone(&parts)));
        Self {
            art: LabelArt::draw(dpi),
            parts,
            press: None,
            pointed: None,
            selected: None,
        }
    }

    /// Draw the icons again when the window is on a monitor with another DPI.
    pub fn follow_dpi(&mut self, dpi: u32) {
        if self.art.dpi != dpi {
            self.art = LabelArt::draw(dpi);
        }
    }

    /// The user pressed the button at this point.
    pub fn press(&mut self, window: &SettingsWindow, input: &EditorInput, at: (f32, f32)) {
        let id = self.with_spec(window, input, |spec| spec.layout().hit(at));
        self.press = id.map(|id| Press {
            id,
            start: at,
            now: at,
            is_dragging: false,
        });
        self.selected = id.map(in_lanes);
        self.show(window, input);
    }

    /// The pointer moved to this point, with or without a pressed button.
    pub fn move_to(&mut self, window: &SettingsWindow, input: &EditorInput, at: (f32, f32)) {
        if let Some(press) = &mut self.press {
            press.now = at;
            let distance = (at.0 - press.start.0).hypot(at.1 - press.start.1);
            press.is_dragging |= distance > DRAG_DISTANCE;
            if press.is_dragging {
                self.show(window, input);
            }
            return;
        }
        let pointed = self.with_spec(window, input, |spec| spec.layout().hit(at));
        if pointed != self.pointed {
            self.pointed = pointed;
            self.show(window, input);
        }
    }

    /// The user released the button. Return the new layout of the label, if it changed.
    pub fn release(
        &mut self,
        window: &SettingsWindow,
        input: &EditorInput,
        at: (f32, f32),
    ) -> Option<TaskbarConfig> {
        let press = self.press.take().filter(|press| press.is_dragging)?;
        let (target, taskbar) = self.with_spec(window, input, |spec| {
            let target = spec.target(press.id, at)?;
            Some((target, spec.drop(press.id, target)))
        })?;
        if let Some(selected) = self.selected.as_mut().filter(|id| id.item.is_some()) {
            selected.area = match target.area {
                Area::Hidden => Area::Hidden,
                Area::Label | Area::Lanes => Area::Lanes,
            };
        }
        (taskbar != *input.taskbar).then_some(taskbar)
    }

    /// The user pressed a key while the editor has the focus.
    pub fn key(
        &mut self,
        window: &SettingsWindow,
        input: &EditorInput,
        key: EditorKey,
    ) -> KeyResult {
        let without_change = |is_used| KeyResult {
            is_used,
            changed: None,
        };
        let step = match key {
            EditorKey::Cancel => return without_change(self.press.take().is_some()),
            EditorKey::Next | EditorKey::Previous => {
                let ids = self.with_spec(window, input, |spec| lane_parts(&spec.layout()));
                self.selected = next_part(&ids, self.selected, key == EditorKey::Next);
                return without_change(self.selected.is_some());
            }
            EditorKey::Left => Step::Left,
            EditorKey::Right => Step::Right,
            EditorKey::Up => Step::Up,
            EditorKey::Down => Step::Down,
        };
        let Some(selected) = self.selected else {
            return without_change(false);
        };
        if self.press.is_some() {
            return without_change(true);
        }
        let moved = self.with_spec(window, input, |spec| spec.step(selected, step));
        self.selected = moved.as_ref().map_or(self.selected, |(_, id)| Some(*id));
        KeyResult {
            is_used: true,
            changed: moved.map(|(taskbar, _)| taskbar),
        }
    }

    /// Forget the part that the pointer holds.
    pub fn cancel(&mut self) {
        self.press = None;
    }

    /// Forget the held and the selected part, for a window that opens again.
    pub fn reset(&mut self) {
        self.cancel();
        self.pointed = None;
        self.selected = None;
    }

    /// Show the layout, and the drag that the user is doing now.
    pub fn show(&mut self, window: &SettingsWindow, input: &EditorInput) {
        let press = self.press.as_ref().filter(|press| press.is_dragging);
        let (layout, held, target) = self.with_spec(window, input, |spec| {
            let layout = spec.layout();
            let held = press.and_then(|press| {
                let rect = held_rect(&layout, press)?;
                Some((press.id, rect))
            });
            let target = press.and_then(|press| spec.target(press.id, press.now));
            (layout, held, target)
        });

        let parts = layout.parts.iter().map(|part| EditorPart {
            text: shown_text(&layout, part).into(),
            is_held: held.is_some_and(|(id, _)| belongs_to(part.id, id)),
            is_refusing: held.is_some_and(|(id, _)| refuses(part.id, id)),
            is_target: held.is_some_and(|(id, _)| takes(part.id, id, target)),
            is_pointed: held.is_none() && self.pointed.is_some_and(|id| is_same(part.id, id)),
            is_selected: held.is_none() && self.selected == Some(part.id),
            ..self.editor_part(part)
        });
        replace_changed(&self.parts, parts.collect());

        let held_parts = held.map_or_else(Vec::new, |(id, _)| group(&layout, id));
        let held_parts = held_parts.iter().map(|part| self.editor_part(part));
        window.set_label_held(ModelRc::new(VecModel::from_iter(held_parts)));
        let cursor = match (held, self.pointed) {
            (Some(_), _) => EditorCursor::Holding,
            (None, Some(_)) => EditorCursor::CanHold,
            (None, None) => EditorCursor::Normal,
        };
        window.set_label_view(editor_view(
            &layout,
            held.map(|(_, rect)| rect),
            target,
            cursor,
        ));
    }

    /// Call `use_spec` with the data that decides where the parts are.
    fn with_spec<T>(
        &self,
        window: &SettingsWindow,
        input: &EditorInput,
        use_spec: impl FnOnce(&EditorSpec) -> T,
    ) -> T {
        let texts = ReadingTexts {
            readings: input.readings,
            now: input.now,
            art: &self.art,
        };
        let width = window.get_label_editor_width();
        use_spec(&EditorSpec {
            taskbar: input.taskbar.clone(),
            tracked: &input.tracked,
            width: if width > 0.0 { width } else { FIRST_WIDTH },
            texts: &texts,
        })
    }

    /// Make the data that the window needs to draw one part.
    fn editor_part(&self, part: &Part) -> EditorPart {
        let PartId { provider, item, .. } = part.id;
        let look = look_of(part.id);
        let has_icon = look != EditorLook::Value && look != EditorLook::Chip;
        EditorPart {
            key: part_key(part.id).into(),
            look,
            x: part.rect.x,
            y: part.rect.y,
            width: part.rect.width,
            height: part.rect.height,
            name: item.map_or(provider.label(), TaskbarItem::label).into(),
            text: part.text.as_str().into(),
            icon: if has_icon {
                self.art.icon(provider)
            } else {
                Image::default()
            },
            icon_follows_text: provider == ProviderId::Codex,
            ..EditorPart::default()
        }
    }
}

/// Replace the entries that changed, so that the window draws only those again.
fn replace_changed(model: &VecModel<EditorPart>, parts: Vec<EditorPart>) {
    while model.row_count() > parts.len() {
        model.remove(model.row_count() - 1);
    }
    for (index, part) in parts.into_iter().enumerate() {
        match model.row_data(index) {
            None => model.push(part),
            Some(shown) if shown != part => model.set_row_data(index, part),
            Some(_) => {}
        }
    }
}

/// Return the box of the held part at the pointer, but inside the editor.
fn held_rect(layout: &EditorLayout, press: &Press) -> Option<Rect> {
    let start = layout.part(press.id)?.rect;
    let inside = |value: f32, size: f32, room: f32| value.clamp(0.0, (room - size).max(0.0));
    let (x, y) = (
        start.x + press.now.0 - press.start.0,
        start.y + press.now.1 - press.start.1,
    );
    Some(Rect {
        x: inside(x, start.width, layout.label.width),
        y: inside(y, start.height, layout.height),
        ..start
    })
}

/// Return the text of a part that nobody holds. An empty lane tells what to do with it.
fn shown_text<'a>(layout: &EditorLayout, part: &'a Part) -> &'a str {
    let is_lane = |id: PartId| id.area == Area::Lanes && id.provider == part.id.provider;
    let has_chip = |other: &Part| is_lane(other.id) && other.id.item.is_some();
    if part.id.item.is_none() && is_lane(part.id) && !layout.parts.iter().any(has_chip) {
        EMPTY_LANE
    } else {
        &part.text
    }
}

/// Return whether two parts show the same thing in different areas.
fn is_same(a: PartId, b: PartId) -> bool {
    (a.provider, a.item) == (b.provider, b.item)
}

/// Return the same thing in the lanes, where the arrow keys move it.
fn in_lanes(id: PartId) -> PartId {
    match id.area {
        Area::Label => PartId {
            area: Area::Lanes,
            ..id
        },
        Area::Lanes | Area::Hidden => id,
    }
}

/// Return whether a part is the held one, or goes with it.
fn belongs_to(part: PartId, held: PartId) -> bool {
    let is_whole_provider = held.item.is_none();
    part == held || (is_whole_provider && (part.area, part.provider) == (held.area, held.provider))
}

/// Return whether a part is in a lane that does not take the held value.
fn refuses(part: PartId, held: PartId) -> bool {
    held.item.is_some() && part.area == Area::Lanes && part.provider != held.provider
}

/// Return whether a part is the lane that gets the held value.
fn takes(part: PartId, held: PartId, target: Option<Target>) -> bool {
    let is_own_lane = part.area == Area::Lanes && part.provider == held.provider;
    let is_value_drop = held.item.is_some() && target.is_some_and(|t| t.area != Area::Hidden);
    is_own_lane && part.item.is_none() && is_value_drop
}

/// Return the held part and the parts that go with it, measured from the corner of the held one.
fn group(layout: &EditorLayout, id: PartId) -> Vec<Part> {
    let Some(origin) = layout.part(id).map(|part| part.rect) else {
        return Vec::new();
    };
    let relative = |part: &Part| Part {
        rect: Rect {
            x: part.rect.x - origin.x,
            y: part.rect.y - origin.y,
            ..part.rect
        },
        ..part.clone()
    };
    let in_group = layout.parts.iter().filter(|part| belongs_to(part.id, id));
    let mut group: Vec<Part> = in_group.map(relative).collect();
    if (id.area, id.item) == (Area::Lanes, None) {
        // Only as wide as its content, so that the line for the drop is visible next to it.
        let chips = group.iter().filter(|part| part.id.item.is_some());
        let end = chips.map(|chip| chip.rect.x + chip.rect.width);
        group[0].rect.width = end.fold(CHIPS_X, f32::max) + LANE_PADDING;
    }
    group
}

/// Return the parts that the Tab key selects, in order.
fn lane_parts(layout: &EditorLayout) -> Vec<PartId> {
    let ids = layout.parts.iter().map(|part| part.id);
    ids.filter(|id| id.area != Area::Label).collect()
}

/// Return the part after or before the selected one. `None` leaves the editor.
fn next_part(ids: &[PartId], selected: Option<PartId>, is_forward: bool) -> Option<PartId> {
    let index = selected.and_then(|id| ids.iter().position(|&other| other == id));
    let next = match (index, is_forward) {
        (Some(index), true) => index + 1,
        (Some(index), false) => index.checked_sub(1)?,
        (None, true) => 0,
        (None, false) => return None,
    };
    ids.get(next).copied()
}

/// Return the look of a part.
fn look_of(id: PartId) -> EditorLook {
    match (id.area, id.item) {
        (Area::Label, None) => EditorLook::Cell,
        (Area::Label, Some(_)) => EditorLook::Value,
        (Area::Lanes, None) => EditorLook::Lane,
        (Area::Lanes, Some(_)) => EditorLook::Chip,
        (Area::Hidden, _) => EditorLook::HiddenChip,
    }
}

/// Return the name of a part, for example `lane/claude/week_left`.
fn part_key(id: PartId) -> String {
    let area = match id.area {
        Area::Label => "label",
        Area::Lanes => "lane",
        Area::Hidden => "hidden",
    };
    match id.item {
        Some(item) => format!("{area}/{}/{}", id.provider.key(), item.key()),
        None => format!("{area}/{}", id.provider.key()),
    }
}

/// Make the data for everything in the editor that is not a part.
fn editor_view(
    layout: &EditorLayout,
    held: Option<Rect>,
    target: Option<Target>,
    cursor: EditorCursor,
) -> EditorView {
    let is_empty = |area| !layout.parts.iter().any(|part| part.id.area == area);
    let nothing = Rect {
        x: 0.0,
        y: 0.0,
        width: 0.0,
        height: 0.0,
    };
    let held = held.unwrap_or(nothing);
    let mark = target.and_then(|target| target.mark).unwrap_or(nothing);
    EditorView {
        font_size: layout.font_size,
        has_value_handles: layout.has_value_handles,
        label_y: layout.label.y,
        label_height: layout.label.height,
        lanes_y: layout.lanes.y,
        hidden_y: layout.hidden.y,
        height: layout.height,
        is_label_empty: is_empty(Area::Label),
        is_hidden_empty: is_empty(Area::Hidden),
        is_hiding: target.is_some_and(|target| target.area == Area::Hidden),
        cursor,
        held_x: held.x,
        held_y: held.y,
        mark_x: mark.x,
        mark_y: mark.y,
        mark_width: mark.width,
        mark_height: mark.height,
    }
}

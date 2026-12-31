//! Places of the parts of the label editor, and where a dragged part goes. No drawing here.
//!
//! The editor has three areas from top to bottom: a preview of the taskbar label, one lane for
//! each provider, and the Hidden lane. All sizes are logical pixels.
//!
//! Nothing moves during a drag. A line shows the new place, and the layout changes on the drop.

use claudemonitor_core::config::TaskbarConfig;
use claudemonitor_core::models::{ProviderId, TaskbarItem};

/// Size of the text in the preview when it has enough room.
pub const LABEL_FONT_SIZE: f32 = 19.0;
/// Size of the text in the lanes.
pub const CHIP_FONT_SIZE: f32 = 12.0;

/// Height of the text above an area.
const CAPTION_HEIGHT: f32 = 24.0;
const AREA_GAP: f32 = 12.0;

/// Free space at the edges of the preview.
const PREVIEW_PADDING: f32 = 12.0;
const CELL_HEIGHT: f32 = 40.0;
const CELL_GAP: f32 = 8.0;
/// Space for the handle and the icon at the start of a cell.
const CELL_HEAD: f32 = 54.0;
const CELL_END: f32 = 7.0;
const VALUE_HEIGHT: f32 = 28.0;
const VALUE_GAP: f32 = 4.0;
/// Free space on both sides of a value together, with and without its handle.
const VALUE_PADDING_WITH_HANDLE: f32 = 25.0;
const VALUE_PADDING: f32 = 14.0;
/// With a smaller text than this, the values have no handles, so that the text gets more room.
const SMALLEST_SCALE_WITH_HANDLES: f32 = 0.8;

/// Free space at the edges of a lane.
pub const LANE_PADDING: f32 = 7.0;
const LANE_GAP: f32 = 6.0;
/// Where the chips of a lane start, after its name.
pub const CHIPS_X: f32 = 102.0;
const CHIP_HEIGHT: f32 = 28.0;
const CHIP_GAP: f32 = 6.0;
/// Everything in a chip that is not text: the handle, the gaps, and the free space.
const CHIP_FRAME: f32 = 38.0;
/// The same for a chip with an icon.
const HIDDEN_CHIP_FRAME: f32 = 53.0;

/// How far the pointer can be from an area that takes the held part.
const REACH: f32 = 48.0;
const MARK_WIDTH: f32 = 2.0;

/// One of the three areas of the editor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Area {
    /// The preview of the label
    Label,
    Lanes,
    Hidden,
}

/// One thing that the user can drag: a provider, or one of its values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PartId {
    pub area: Area,
    pub provider: ProviderId,
    pub item: Option<TaskbarItem>,
}

/// A box in the editor.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Rect {
    /// Return the middle of the box.
    pub fn center(&self) -> (f32, f32) {
        (self.x + self.width / 2.0, self.y + self.height / 2.0)
    }

    fn right(&self) -> f32 {
        self.x + self.width
    }

    fn bottom(&self) -> f32 {
        self.y + self.height
    }

    /// Return how far this point is from the box, or zero when it is inside.
    fn distance(&self, (x, y): (f32, f32)) -> f32 {
        let outside = |value: f32, start: f32, end: f32| (start - value).max(value - end).max(0.0);
        outside(x, self.x, self.right()).hypot(outside(y, self.y, self.bottom()))
    }

    /// Return whether the point is in the box.
    fn contains(&self, at: (f32, f32)) -> bool {
        self.distance(at) == 0.0
    }
}

/// One part, its box, and the text of its value.
#[derive(Debug, Clone, PartialEq)]
pub struct Part {
    pub id: PartId,
    pub rect: Rect,
    pub text: String,
}

/// Writes the values and measures them.
pub trait LabelTexts {
    /// Write these values of one provider as the label shows them.
    fn row(&self, provider: ProviderId, items: &[TaskbarItem]) -> Vec<(TaskbarItem, String)>;
    /// Write one value on its own.
    fn value(&self, provider: ProviderId, item: TaskbarItem) -> String;
    /// Return the width of a text at [`LABEL_FONT_SIZE`].
    fn width(&self, text: &str) -> f32;
}

/// Everything that decides where the parts are.
#[derive(Clone)]
pub struct EditorSpec<'a> {
    pub taskbar: TaskbarConfig,
    /// The providers that the application tracks. The editor shows no others.
    pub tracked: &'a [ProviderId],
    pub width: f32,
    pub texts: &'a dyn LabelTexts,
}

/// The parts of the editor in their places. A later part is on top of an earlier one.
#[derive(Debug, Clone, PartialEq)]
pub struct EditorLayout {
    pub parts: Vec<Part>,
    /// Size of the text in the preview.
    pub font_size: f32,
    /// Whether the values of the preview have handles.
    pub has_value_handles: bool,
    pub label: Rect,
    pub lanes: Rect,
    pub hidden: Rect,
    pub height: f32,
    /// The values that the user chose. The label can also show others.
    taskbar: TaskbarConfig,
}

/// Where a held part goes when the user drops it now.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Target {
    pub area: Area,
    /// The place among the other providers, or among the other values of the provider.
    pub place: usize,
    /// The line that shows this place. The Hidden lane has none.
    pub mark: Option<Rect>,
}

/// A step that an arrow key does with a part.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Left,
    Right,
    Up,
    Down,
}

/// Puts chips next to each other, and starts a new row when there is no more room.
struct ChipRows {
    right: f32,
    x: f32,
    y: f32,
}

impl ChipRows {
    /// Start in a lane with this top edge.
    fn new(lane_y: f32, width: f32) -> Self {
        Self {
            right: width - LANE_PADDING,
            x: CHIPS_X,
            y: lane_y + LANE_PADDING,
        }
    }

    /// Return the box of the next chip.
    fn next(&mut self, width: f32) -> Rect {
        if self.x > CHIPS_X && self.x + width > self.right {
            self.x = CHIPS_X;
            self.y += CHIP_HEIGHT + CHIP_GAP;
        }
        let x = self.x;
        self.x += width + CHIP_GAP;
        Rect {
            x,
            y: self.y,
            width,
            height: CHIP_HEIGHT,
        }
    }

    /// Return the bottom edge of the lane around all chips.
    fn lane_bottom(&self) -> f32 {
        self.y + CHIP_HEIGHT + LANE_PADDING
    }
}

/// The values of one provider in the preview.
struct PreviewRow {
    provider: ProviderId,
    /// Each value with the width of its text at full size.
    values: Vec<(TaskbarItem, String, f32)>,
}

impl PreviewRow {
    /// Return the width that does not get smaller with the text.
    fn fixed_width(&self, padding: f32) -> f32 {
        let count = self.values.len() as f32;
        count * padding + (count - 1.0).max(0.0) * VALUE_GAP
    }

    /// Return the width of all texts at full size.
    fn text_width(&self) -> f32 {
        self.values.iter().map(|(_, _, width)| width).sum()
    }
}

impl EditorSpec<'_> {
    /// Return the tracked providers in the order of the label.
    fn listed(&self) -> Vec<ProviderId> {
        let mut providers = self.taskbar.providers.clone();
        providers.retain(|provider| self.tracked.contains(provider));
        providers
    }

    /// Put every part in its place.
    pub fn layout(&self) -> EditorLayout {
        // Room for all tracked providers, so that nothing jumps when one is hidden.
        let rows = self.tracked.len().clamp(1, 2) as f32;
        let label = Rect {
            x: 0.0,
            y: CAPTION_HEIGHT,
            width: self.width,
            height: 2.0 * PREVIEW_PADDING + rows * CELL_HEIGHT + (rows - 1.0) * CELL_GAP,
        };
        let mut parts = Vec::new();
        let (scale, has_value_handles) = self.place_preview(label, &mut parts);
        let lanes = self.place_lanes(label.bottom() + AREA_GAP + CAPTION_HEIGHT, &mut parts);
        let hidden = self.place_hidden(lanes.bottom() + LANE_GAP, &mut parts);
        EditorLayout {
            parts,
            font_size: LABEL_FONT_SIZE * scale,
            has_value_handles,
            label,
            lanes,
            hidden,
            height: hidden.bottom(),
            taskbar: self.taskbar.clone(),
        }
    }

    /// Return the rows of the preview: the providers that have at least one value.
    fn preview_rows(&self) -> Vec<PreviewRow> {
        let mut providers = self.listed();
        providers.retain(|&provider| !self.taskbar.items(provider).is_empty());
        let row = |provider| {
            let texts = self.texts.row(provider, self.taskbar.items(provider));
            let with_width = |(item, text): (TaskbarItem, String)| {
                let width = self.texts.width(&text);
                (item, text, width)
            };
            PreviewRow {
                provider,
                values: texts.into_iter().map(with_width).collect(),
            }
        };
        providers.into_iter().map(row).collect()
    }

    /// Place the cells and values of the preview.
    ///
    /// Return the scale of the text, and whether the values have handles.
    fn place_preview(&self, area: Rect, parts: &mut Vec<Part>) -> (f32, bool) {
        let rows = self.preview_rows();
        let columns = rows.len().div_ceil(2).max(1) as f32;
        let gaps = (columns - 1.0) * CELL_GAP;
        let cell_room = (area.width - 2.0 * PREVIEW_PADDING - gaps) / columns;
        let room = cell_room - CELL_HEAD - CELL_END;
        // Long rows get a smaller text instead of a cut one.
        let scale_with = |padding: f32| {
            let scale = |row: &PreviewRow| (room - row.fixed_width(padding)) / row.text_width();
            rows.iter().map(scale).fold(1.0, f32::min).max(0.1)
        };
        let has_handles = scale_with(VALUE_PADDING_WITH_HANDLE) >= SMALLEST_SCALE_WITH_HANDLES;
        let padding = if has_handles {
            VALUE_PADDING_WITH_HANDLE
        } else {
            VALUE_PADDING
        };
        let scale = scale_with(padding);

        let row_width = |row: &PreviewRow| row.fixed_width(padding) + row.text_width() * scale;
        let widest = rows.iter().map(row_width).fold(0.0, f32::max);
        let cell_width = CELL_HEAD + widest + CELL_END;
        let used_rows = rows.len().clamp(1, 2) as f32;
        let used_height = used_rows * CELL_HEIGHT + (used_rows - 1.0) * CELL_GAP;
        let left = area.center().0 - (columns * cell_width + gaps) / 2.0;
        let top = area.center().1 - used_height / 2.0;
        for (place, row) in rows.into_iter().enumerate() {
            let cell = Rect {
                x: left + (place / 2) as f32 * (cell_width + CELL_GAP),
                y: top + (place % 2) as f32 * (CELL_HEIGHT + CELL_GAP),
                width: cell_width,
                height: CELL_HEIGHT,
            };
            let mut push = |item, rect, text| {
                let id = PartId {
                    area: Area::Label,
                    provider: row.provider,
                    item,
                };
                parts.push(Part { id, rect, text });
            };
            push(None, cell, String::new());
            let mut x = cell.x + CELL_HEAD;
            for (item, text, text_width) in row.values {
                let rect = Rect {
                    x,
                    y: cell.y + (CELL_HEIGHT - VALUE_HEIGHT) / 2.0,
                    width: text_width * scale + padding,
                    height: VALUE_HEIGHT,
                };
                x = rect.right() + VALUE_GAP;
                push(Some(item), rect, text);
            }
        }
        (scale, has_handles)
    }

    /// Place one lane with chips for each provider. Return the area of all lanes.
    fn place_lanes(&self, top: f32, parts: &mut Vec<Part>) -> Rect {
        let mut y = top;
        for provider in self.listed() {
            let id = |item| PartId {
                area: Area::Lanes,
                provider,
                item,
            };
            let mut chips = ChipRows::new(y, self.width);
            let place_chip = |&item: &TaskbarItem| {
                let text = self.texts.value(provider, item);
                let width = self.chip_text_width(item.label()) + self.chip_text_width(&text);
                Part {
                    id: id(Some(item)),
                    rect: chips.next(CHIP_FRAME + width),
                    text,
                }
            };
            let items = self.taskbar.items(provider);
            let placed: Vec<Part> = items.iter().map(place_chip).collect();
            let lane = Rect {
                x: 0.0,
                y,
                width: self.width,
                height: chips.lane_bottom() - y,
            };
            parts.push(Part {
                id: id(None),
                rect: lane,
                text: String::new(),
            });
            parts.extend(placed);
            y = lane.bottom() + LANE_GAP;
        }
        Rect {
            x: 0.0,
            y: top,
            width: self.width,
            height: (y - LANE_GAP - top).max(0.0),
        }
    }

    /// Place the values that the label does not show. Return the Hidden lane.
    fn place_hidden(&self, top: f32, parts: &mut Vec<Part>) -> Rect {
        let mut chips = ChipRows::new(top, self.width);
        for (provider, item) in self.hidden_values() {
            let width = HIDDEN_CHIP_FRAME + self.chip_text_width(item.label());
            parts.push(Part {
                id: PartId {
                    area: Area::Hidden,
                    provider,
                    item: Some(item),
                },
                rect: chips.next(width),
                text: String::new(),
            });
        }
        Rect {
            x: 0.0,
            y: top,
            width: self.width,
            height: chips.lane_bottom() - top,
        }
    }

    /// Return the values that the label does not show, always in the same order.
    fn hidden_values(&self) -> Vec<(ProviderId, TaskbarItem)> {
        let all = |&provider: &ProviderId| TaskbarItem::ALL.map(|item| (provider, item));
        let mut values: Vec<_> = self.tracked.iter().flat_map(all).collect();
        values.retain(|(provider, item)| !self.taskbar.items(*provider).contains(item));
        values
    }

    /// Return the width of a text in a chip.
    fn chip_text_width(&self, text: &str) -> f32 {
        self.texts.width(text) * CHIP_FONT_SIZE / LABEL_FONT_SIZE
    }

    /// Return where a held part goes when the pointer is at this point.
    ///
    /// `None` puts it back: the pointer is far away, or on the lane of another provider.
    pub fn target(&self, id: PartId, at: (f32, f32)) -> Option<Target> {
        let layout = self.layout();
        let is_refused = |part: &Part| {
            let is_lane = part.id.area == Area::Lanes && part.id.item.is_none();
            is_lane && part.id.provider != id.provider && part.rect.contains(at)
        };
        if id.item.is_some() && layout.parts.iter().any(is_refused) {
            return None;
        }
        let zone = |area| match (area, id.item) {
            (Area::Hidden, _) => Some(layout.hidden),
            (Area::Label, None) => Some(layout.label),
            (Area::Lanes, None) => Some(layout.lanes),
            (area, Some(_)) => layout.provider_rect(area, id.provider),
        };
        let (distance, area, zone) = [Area::Hidden, Area::Lanes, Area::Label]
            .into_iter()
            .filter_map(|area| zone(area).map(|zone| (zone.distance(at), area, zone)))
            .min_by(|a, b| a.0.total_cmp(&b.0))?;
        if distance > REACH {
            return None;
        }
        Some(match (area, id.item) {
            (Area::Hidden, _) => Target {
                area,
                place: 0,
                mark: None,
            },
            (_, Some(item)) => self.value_target(&layout, area, zone, (id.provider, item), at),
            (_, None) => self.provider_target(&layout, area, id.provider, at),
        })
    }

    /// Return the place of a held value among the other values of its provider.
    fn value_target(
        &self,
        layout: &EditorLayout,
        area: Area,
        zone: Rect,
        (provider, held): (ProviderId, TaskbarItem),
        at: (f32, f32),
    ) -> Target {
        // The label can show a value that the user did not choose.
        let mut others = self.taskbar.items(provider).to_vec();
        others.retain(|&item| item != held);
        let is_other = |part: &&Part| {
            let is_here = part.id.area == area && part.id.provider == provider;
            is_here && part.id.item.is_some_and(|item| others.contains(&item))
        };
        let seen: Vec<&Part> = layout.parts.iter().filter(is_other).collect();
        let rects: Vec<Rect> = seen.iter().map(|part| part.rect).collect();
        let gap = match area {
            Area::Label => VALUE_GAP,
            Area::Lanes | Area::Hidden => CHIP_GAP,
        };
        let (place, mark) = place_in_rows(&rects, gap, at);
        let at_the_start = Rect {
            x: CHIPS_X,
            y: zone.center().1 - CHIP_HEIGHT / 2.0,
            width: MARK_WIDTH,
            height: CHIP_HEIGHT,
        };
        // The label leaves out values that the account does not have.
        let seen: Vec<TaskbarItem> = seen.iter().filter_map(|part| part.id.item).collect();
        Target {
            area,
            place: place_among(&others, &seen, place),
            mark: mark.or((area == Area::Lanes).then_some(at_the_start)),
        }
    }

    /// Return the place of a held provider among the other tracked ones.
    fn provider_target(
        &self,
        layout: &EditorLayout,
        area: Area,
        held: ProviderId,
        at: (f32, f32),
    ) -> Target {
        let is_other = |part: &&Part| {
            part.id.area == area && part.id.item.is_none() && part.id.provider != held
        };
        let seen: Vec<&Part> = layout.parts.iter().filter(is_other).collect();
        let rects: Vec<Rect> = seen.iter().map(|part| part.rect).collect();
        let gap = match area {
            Area::Label => CELL_GAP,
            Area::Lanes | Area::Hidden => LANE_GAP,
        };
        // The pointer can be next to the editor, but there is no column.
        let at = (at.0.clamp(0.0, self.width), at.1);
        let (place, mark) = place_in_columns(&rects, gap, at);
        // The preview leaves out the providers without values.
        let seen: Vec<ProviderId> = seen.iter().map(|part| part.id.provider).collect();
        let mut others = self.listed();
        others.retain(|&provider| provider != held);
        Target {
            area,
            place: place_among(&others, &seen, place),
            mark,
        }
    }

    /// Return the layout of the label after this part is dropped there.
    pub fn drop(&self, id: PartId, target: Target) -> TaskbarConfig {
        let mut taskbar = self.taskbar.clone();
        let is_hiding = target.area == Area::Hidden;
        match id.item {
            Some(item) => {
                let place = (!is_hiding).then_some(target.place);
                taskbar.move_item(id.provider, item, place);
            }
            None if is_hiding => taskbar.hide_provider(id.provider),
            None => taskbar.move_provider(id.provider, target.place, self.tracked),
        }
        taskbar
    }

    /// Move a part of the lanes with an arrow key. Return the new layout, and the moved part.
    ///
    /// `None` means that the part cannot go there.
    pub fn step(&self, id: PartId, step: Step) -> Option<(TaskbarConfig, PartId)> {
        let next = |index: usize, count: usize, back: Step| {
            let place = if step == back {
                index.checked_sub(1)?
            } else {
                index + 1
            };
            (place < count).then_some(place)
        };
        let (area, place) = match (id.item, id.area, step) {
            (None, _, Step::Up | Step::Down) => {
                let listed = self.listed();
                let index = listed.iter().position(|&other| other == id.provider)?;
                (id.area, next(index, listed.len(), Step::Up)?)
            }
            (Some(item), Area::Lanes, Step::Left | Step::Right) => {
                let items = self.taskbar.items(id.provider);
                let index = items.iter().position(|&other| other == item)?;
                (Area::Lanes, next(index, items.len(), Step::Left)?)
            }
            (Some(_), Area::Lanes, Step::Down) => (Area::Hidden, 0),
            (Some(_), Area::Hidden, Step::Up) => (Area::Lanes, usize::MAX),
            _ => return None,
        };
        let target = Target {
            area,
            place,
            mark: None,
        };
        Some((self.drop(id, target), PartId { area, ..id }))
    }
}

impl EditorLayout {
    /// Return this part, or `None` when it is not in the editor now.
    pub fn part(&self, id: PartId) -> Option<&Part> {
        self.parts.iter().find(|part| part.id == id)
    }

    /// Return the box of a provider in one area.
    fn provider_rect(&self, area: Area, provider: ProviderId) -> Option<Rect> {
        let id = PartId {
            area,
            provider,
            item: None,
        };
        self.part(id).map(|part| part.rect)
    }

    /// Return the part at this point.
    pub fn hit(&self, at: (f32, f32)) -> Option<PartId> {
        let is_below = |part: &&Part| part.rect.contains(at);
        let id = self.parts.iter().rev().find(is_below)?.id;
        let is_chosen = |item| self.taskbar.items(id.provider).contains(&item);
        let is_extra = id.area == Area::Label && !id.item.is_none_or(is_chosen);
        Some(if is_extra {
            PartId { item: None, ..id }
        } else {
            id
        })
    }
}

/// Find the place of a point among boxes that go from left to right and then to the next row.
///
/// Return the place and the line that shows it. There is no line without a box.
fn place_in_rows(rects: &[Rect], gap: f32, (x, y): (f32, f32)) -> (usize, Option<Rect>) {
    let (Some(first), Some(last)) = (rects.first(), rects.last()) else {
        return (0, None);
    };
    // A point above or below the boxes counts for the nearest row.
    let y = y.clamp(first.y, last.bottom());
    let is_past = |rect: &Rect| {
        let is_below = y > rect.bottom() + gap / 2.0;
        is_below || (y > rect.y - gap / 2.0 && x > rect.center().0)
    };
    let place = rects.iter().take_while(|rect| is_past(rect)).count();
    let is_in_row = |rect: &&Rect| y > rect.y - gap / 2.0;
    let line = |x: f32, rect: &Rect| Rect {
        x: x - MARK_WIDTH / 2.0,
        width: MARK_WIDTH,
        ..*rect
    };
    let before_next = |rect: &Rect| line(rect.x - gap / 2.0, rect);
    let after_previous = |rect: &Rect| line(rect.right() + gap / 2.0, rect);
    let next = rects.get(place);
    let previous = place.checked_sub(1).and_then(|index| rects.get(index));
    let mark = next
        .filter(is_in_row)
        .map(before_next)
        .or(previous.map(after_previous))
        .or(next.map(before_next));
    (place, mark)
}

/// Find the place of a point among boxes that go from top to bottom and then to the next column.
///
/// Return the place and the line that shows it. There is no line without a box.
fn place_in_columns(rects: &[Rect], gap: f32, (x, y): (f32, f32)) -> (usize, Option<Rect>) {
    let is_past = |rect: &Rect| {
        let is_right = x > rect.right() + gap / 2.0;
        is_right || (x > rect.x - gap / 2.0 && y > rect.center().1)
    };
    let place = rects.iter().take_while(|rect| is_past(rect)).count();
    let is_in_column = |rect: &&Rect| x > rect.x - gap / 2.0;
    let line = |y: f32, rect: &Rect| Rect {
        y: y - MARK_WIDTH / 2.0,
        height: MARK_WIDTH,
        ..*rect
    };
    let before_next = |rect: &Rect| line(rect.y - gap / 2.0, rect);
    let after_previous = |rect: &Rect| line(rect.bottom() + gap / 2.0, rect);
    let next = rects.get(place);
    let previous = place.checked_sub(1).and_then(|index| rects.get(index));
    let mark = next
        .filter(is_in_column)
        .map(before_next)
        .or(previous.map(after_previous))
        .or(next.map(before_next));
    (place, mark)
}

/// Turn a place among the entries that the user sees into a place among all entries.
fn place_among<T: PartialEq>(all: &[T], seen: &[T], place: usize) -> usize {
    let index_of = |entry: &T| all.iter().position(|other| other == entry);
    if let Some(next) = seen.get(place) {
        return index_of(next).unwrap_or(all.len());
    }
    let after_last = seen.last().and_then(index_of).map(|last| last + 1);
    after_last.unwrap_or(all.len())
}

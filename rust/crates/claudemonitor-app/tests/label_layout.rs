//! Places of the parts of the label editor, and where a dragged part goes.

use claudemonitor_app::label_layout::{
    Area, EditorLayout, EditorSpec, LabelTexts, PartId, Rect, Step,
};
use claudemonitor_core::config::TaskbarConfig;
use claudemonitor_core::models::{ProviderId, TaskbarItem};

use Area::{Hidden, Label, Lanes};
use ProviderId::{Claude, Codex, Gemini};
use TaskbarItem::{FiveHourLeft, FiveHourReset, WeekLeft, WeekReset};

/// Texts where every letter is 9 pixels wide.
struct PlainTexts;

impl LabelTexts for PlainTexts {
    fn row(&self, _: ProviderId, items: &[TaskbarItem]) -> Vec<(TaskbarItem, String)> {
        let entry = |&item: &TaskbarItem| (item, item.label().to_string());
        items.iter().map(entry).collect()
    }

    fn value(&self, _: ProviderId, _: TaskbarItem) -> String {
        "84%".to_string()
    }

    fn width(&self, text: &str) -> f32 {
        text.chars().count() as f32 * 9.0
    }
}

/// An account without a 5-hour limit: the label shows the weekly limit instead.
struct WeeklyOnly;

impl LabelTexts for WeeklyOnly {
    fn row(&self, _: ProviderId, _: &[TaskbarItem]) -> Vec<(TaskbarItem, String)> {
        vec![(WeekLeft, "64%".to_string())]
    }

    fn value(&self, _: ProviderId, _: TaskbarItem) -> String {
        "–".to_string()
    }

    fn width(&self, text: &str) -> f32 {
        PlainTexts.width(text)
    }
}

/// Return the id of a provider in this area.
fn provider(area: Area, provider: ProviderId) -> PartId {
    PartId {
        area,
        provider,
        item: None,
    }
}

/// Return the id of a value in this area.
fn value(area: Area, provider: ProviderId, item: TaskbarItem) -> PartId {
    PartId {
        area,
        provider,
        item: Some(item),
    }
}

/// An editor with this layout, 800 pixels wide.
fn spec(taskbar: TaskbarConfig) -> EditorSpec<'static> {
    EditorSpec {
        taskbar,
        tracked: &ProviderId::ALL,
        width: 800.0,
        texts: &PlainTexts,
    }
}

/// The default editor: three providers with two values each.
fn default_spec() -> EditorSpec<'static> {
    spec(TaskbarConfig::default())
}

/// The default layout, but Codex shows these values.
fn with_codex(items: &[TaskbarItem]) -> TaskbarConfig {
    TaskbarConfig {
        codex_items: items.to_vec(),
        ..TaskbarConfig::default()
    }
}

/// Return the box of a part.
fn rect(layout: &EditorLayout, id: PartId) -> Rect {
    let part = layout.part(id);
    part.unwrap_or_else(|| panic!("{id:?} is not shown")).rect
}

/// Return a point in the left part (`0.0`) up to the right part (`1.0`) of a box.
fn point(rect: Rect, along: f32) -> (f32, f32) {
    (rect.x + rect.width * along, rect.center().1)
}

/// Drop a part at this point and return the new layout.
fn drop_at(spec: &EditorSpec, id: PartId, at: (f32, f32)) -> TaskbarConfig {
    spec.target(id, at)
        .map_or(spec.taskbar.clone(), |target| spec.drop(id, target))
}

#[test]
fn the_preview_has_two_providers_in_a_column_as_the_taskbar() {
    let spec = default_spec();
    let layout = spec.layout();
    let [claude, codex, gemini] = ProviderId::ALL.map(|p| rect(&layout, provider(Label, p)));
    assert_eq!(claude.x, codex.x);
    assert!(codex.y > claude.y);
    assert!(gemini.x > claude.x + claude.width);
    assert_eq!(gemini.y, claude.y);
    let right = spec.width - gemini.x - gemini.width;
    assert!((claude.x - right).abs() < 0.01, "in the middle");
}

#[test]
fn no_part_is_outside_the_editor_or_on_top_of_a_neighbour() {
    let mut one_has_all = with_codex(&[]);
    one_has_all.claude_items = TaskbarItem::ALL.to_vec();
    let mut all_have_all = one_has_all.clone();
    all_have_all.codex_items = TaskbarItem::ALL.to_vec();
    all_have_all.gemini_items = TaskbarItem::ALL.to_vec();
    for taskbar in [TaskbarConfig::default(), one_has_all, all_have_all] {
        for width in [460.0, 620.0, 760.0, 1200.0] {
            let spec = EditorSpec {
                width,
                ..spec(taskbar.clone())
            };
            let layout = spec.layout();
            for part in &layout.parts {
                let Rect { x, y, .. } = part.rect;
                let (right, bottom) = (x + part.rect.width, y + part.rect.height);
                assert!(x >= 0.0 && y >= 0.0, "{part:?}");
                assert!(right <= width + 0.01, "{width}: {part:?}");
                assert!(bottom <= layout.height, "{part:?}");
            }
            let small: Vec<Rect> = layout
                .parts
                .iter()
                .filter(|part| part.id.item.is_some())
                .map(|part| part.rect)
                .collect();
            for (index, a) in small.iter().enumerate() {
                for b in &small[index + 1..] {
                    let apart = a.x + a.width <= b.x + 0.01
                        || b.x + b.width <= a.x + 0.01
                        || a.y + a.height <= b.y
                        || b.y + b.height <= a.y;
                    assert!(apart, "{width}: {a:?} {b:?}");
                }
            }
        }
    }
}

#[test]
fn every_value_is_in_its_lane_or_in_hidden() {
    let layout = default_spec().layout();
    for p in ProviderId::ALL {
        for item in TaskbarItem::ALL {
            let is_shown = matches!(item, FiveHourLeft | FiveHourReset);
            assert_eq!(layout.part(value(Lanes, p, item)).is_some(), is_shown);
            assert_eq!(layout.part(value(Label, p, item)).is_some(), is_shown);
            assert_eq!(layout.part(value(Hidden, p, item)).is_some(), !is_shown);
        }
    }
    let in_lane = rect(&layout, value(Lanes, Codex, FiveHourLeft));
    let lane = rect(&layout, provider(Lanes, Codex));
    assert!(in_lane.y > lane.y && in_lane.y + in_lane.height < lane.y + lane.height);
}

#[test]
fn long_lanes_get_a_second_row_and_long_labels_a_smaller_text() {
    let layout_with = |width| {
        let spec = spec(with_codex(&TaskbarItem::ALL));
        EditorSpec { width, ..spec }.layout()
    };
    let (wide, narrow) = (layout_with(1200.0), layout_with(460.0));
    let lane = provider(Lanes, Codex);
    assert!(rect(&narrow, lane).height > rect(&wide, lane).height);
    assert!(narrow.font_size < wide.font_size);
    assert!(wide.has_value_handles && !narrow.has_value_handles);
}

#[test]
fn a_provider_without_values_has_a_lane_but_no_place_in_the_preview() {
    let spec = spec(with_codex(&[]));
    let layout = spec.layout();
    assert!(layout.part(provider(Label, Codex)).is_none());
    assert!(layout.part(provider(Lanes, Codex)).is_some());

    // Codex is between the two in the order, but the user does not see it in the preview.
    let below = {
        let gemini = rect(&layout, provider(Label, Gemini));
        (gemini.x + 10.0, gemini.y + gemini.height)
    };
    let moved = drop_at(&spec, provider(Label, Claude), below);
    assert_eq!(moved.providers, [Codex, Gemini, Claude]);
}

#[test]
fn the_preview_keeps_its_height_when_a_provider_is_hidden() {
    let (all, fewer) = (default_spec().layout(), spec(with_codex(&[])).layout());
    assert_eq!(all.label, fewer.label);
    assert_eq!(all.lanes, fewer.lanes);
}

#[test]
fn a_provider_moves_in_the_preview_and_in_the_lanes() {
    let spec = default_spec();
    let layout = spec.layout();
    // The part of the box that is below its middle is the place after it.
    let edge = |id, down: bool| {
        let rect = rect(&layout, id);
        let y = rect.y + rect.height * if down { 0.8 } else { 0.2 };
        (rect.x + 20.0, y)
    };
    for from_area in [Label, Lanes] {
        for to_area in [Label, Lanes] {
            for (from, to, down, expected) in [
                (Claude, Codex, true, [Codex, Claude, Gemini]),
                (Claude, Gemini, true, [Codex, Gemini, Claude]),
                (Claude, Gemini, false, [Codex, Claude, Gemini]),
                (Gemini, Claude, false, [Gemini, Claude, Codex]),
                (Codex, Claude, true, [Claude, Codex, Gemini]),
                (Codex, Codex, true, [Claude, Codex, Gemini]),
            ] {
                let at = edge(provider(to_area, to), down);
                let moved = drop_at(&spec, provider(from_area, from), at);
                assert_eq!(moved.providers, expected, "{to_area:?} {from:?} {to:?}");
                assert_eq!(moved.items(from), [FiveHourLeft, FiveHourReset]);
            }
        }
    }
}

#[test]
fn a_value_moves_in_the_preview_and_in_its_lane() {
    let spec = spec(with_codex(&[FiveHourLeft, FiveHourReset, WeekLeft]));
    let layout = spec.layout();
    for from_area in [Label, Lanes] {
        for to_area in [Label, Lanes] {
            for (from, to, along, expected) in [
                (
                    FiveHourLeft,
                    WeekLeft,
                    0.8,
                    [FiveHourReset, WeekLeft, FiveHourLeft],
                ),
                (
                    FiveHourLeft,
                    WeekLeft,
                    0.2,
                    [FiveHourReset, FiveHourLeft, WeekLeft],
                ),
                (
                    WeekLeft,
                    FiveHourLeft,
                    0.2,
                    [WeekLeft, FiveHourLeft, FiveHourReset],
                ),
                (
                    FiveHourReset,
                    FiveHourReset,
                    0.5,
                    [FiveHourLeft, FiveHourReset, WeekLeft],
                ),
            ] {
                let at = point(rect(&layout, value(to_area, Codex, to)), along);
                let moved = drop_at(&spec, value(from_area, Codex, from), at);
                assert_eq!(moved.items(Codex), expected, "{to_area:?} {from:?} {to:?}");
                assert_eq!(moved.items(Claude), spec.taskbar.items(Claude));
            }
        }
    }
}

#[test]
fn a_hidden_value_can_go_into_the_preview_or_into_its_lane() {
    let spec = default_spec();
    let layout = spec.layout();
    for area in [Label, Lanes] {
        let at = point(rect(&layout, value(area, Claude, FiveHourReset)), 0.2);
        let moved = drop_at(&spec, value(Hidden, Claude, WeekLeft), at);
        assert_eq!(
            moved.items(Claude),
            [FiveHourLeft, WeekLeft, FiveHourReset],
            "{area:?}"
        );
    }
}

#[test]
fn a_part_dropped_on_hidden_is_no_longer_shown() {
    let spec = default_spec();
    let hidden = spec.layout().hidden.center();
    for area in [Label, Lanes] {
        let moved = drop_at(&spec, provider(area, Codex), hidden);
        assert_eq!(moved.items(Codex), []);
        assert_eq!(moved.providers, ProviderId::ALL, "it keeps its place");
        let moved = drop_at(&spec, value(area, Codex, FiveHourReset), hidden);
        assert_eq!(moved.items(Codex), [FiveHourLeft]);
        assert_eq!(moved.items(Claude), [FiveHourLeft, FiveHourReset]);
    }
    let id = value(Hidden, Codex, WeekLeft);
    assert_eq!(drop_at(&spec, id, hidden), spec.taskbar);
}

#[test]
fn a_value_goes_into_an_empty_lane() {
    let spec = spec(with_codex(&[]));
    let lane = rect(&spec.layout(), provider(Lanes, Codex));
    let id = value(Hidden, Codex, WeekReset);
    let target = spec.target(id, lane.center()).unwrap();
    let mark = target.mark.expect("the line is at the start of the lane");
    assert!(mark.x > lane.x && mark.x < lane.center().0);
    assert_eq!(spec.drop(id, target).items(Codex), [WeekReset]);
}

#[test]
fn the_lane_of_another_provider_refuses_a_value() {
    let spec = default_spec();
    let layout = spec.layout();
    for lane in [Codex, Gemini] {
        let at = rect(&layout, provider(Lanes, lane)).center();
        assert_eq!(spec.target(value(Lanes, Claude, FiveHourLeft), at), None);
        assert_eq!(spec.target(value(Hidden, Claude, WeekLeft), at), None);
    }
}

#[test]
fn a_drop_far_from_every_place_changes_nothing() {
    let spec = default_spec();
    let below = (400.0, spec.layout().height + 200.0);
    assert_eq!(spec.target(provider(Lanes, Claude), below), None);
    assert_eq!(spec.target(value(Lanes, Claude, FiveHourLeft), below), None);
}

#[test]
fn the_line_is_between_the_neighbours_of_the_new_place() {
    let spec = default_spec();
    let layout = spec.layout();
    let chip = rect(&layout, value(Lanes, Claude, FiveHourReset));
    let mark = |id, at| spec.target(id, at).unwrap().mark.unwrap();
    let week = value(Hidden, Claude, WeekLeft);

    let before = mark(week, point(chip, 0.2));
    assert!(before.x + before.width <= chip.x && before.x > chip.x - 10.0);
    assert_eq!((before.y, before.height), (chip.y, chip.height));
    let after = mark(week, point(chip, 0.8));
    assert!(after.x >= chip.x + chip.width && after.x < chip.x + chip.width + 10.0);

    // A provider goes between two lanes, or between two rows of the preview.
    for area in [Label, Lanes] {
        let claude = rect(&layout, provider(area, Claude));
        let above = mark(provider(area, Codex), (claude.x + 20.0, claude.y + 2.0));
        assert!(above.y + above.height <= claude.y, "{area:?}");
        assert_eq!((above.x, above.width), (claude.x, claude.width));
        let below = mark(provider(area, Gemini), (claude.x + 20.0, claude.y + 38.0));
        let bottom = claude.y + claude.height;
        assert!(below.y >= bottom && below.y < bottom + 10.0, "{area:?}");
    }
}

#[test]
fn a_pointer_a_little_above_or_below_a_lane_still_finds_the_place() {
    let spec = default_spec();
    let layout = spec.layout();
    let chip = rect(&layout, value(Lanes, Claude, FiveHourLeft));
    let above = (chip.x + 5.0, layout.lanes.y - 8.0);
    let moved = drop_at(&spec, value(Lanes, Claude, FiveHourReset), above);
    assert_eq!(moved.items(Claude), [FiveHourReset, FiveHourLeft]);
}

#[test]
fn the_pointer_finds_the_part_below_it() {
    let layout = default_spec().layout();
    for id in [
        value(Label, Gemini, FiveHourReset),
        value(Lanes, Codex, FiveHourLeft),
        value(Hidden, Claude, WeekReset),
    ] {
        assert_eq!(layout.hit(rect(&layout, id).center()), Some(id));
    }
    for area in [Label, Lanes] {
        let id = provider(area, Codex);
        let rect = rect(&layout, id);
        assert_eq!(layout.hit((rect.x + 16.0, rect.center().1)), Some(id));
    }
    assert_eq!(layout.hit((2.0, 2.0)), None);
    assert_eq!(layout.hit((5.0, layout.height + 50.0)), None);
}

#[test]
fn a_value_that_the_user_did_not_choose_is_a_part_of_its_provider() {
    let spec = EditorSpec {
        texts: &WeeklyOnly,
        ..default_spec()
    };
    let layout = spec.layout();
    let shown = rect(&layout, value(Label, Claude, WeekLeft)).center();
    assert_eq!(layout.hit(shown), Some(provider(Label, Claude)));
}

#[test]
fn an_editor_without_providers_has_no_parts() {
    let spec = EditorSpec {
        tracked: &[],
        ..default_spec()
    };
    let layout = spec.layout();
    assert!(layout.parts.is_empty());
    assert!(layout.height > layout.hidden.y);
}

#[test]
fn the_arrow_keys_move_a_part() {
    let spec = default_spec();
    let step = |id, step| spec.step(id, step);

    let claude = provider(Lanes, Claude);
    let (moved, id) = step(claude, Step::Down).unwrap();
    assert_eq!((moved.providers, id), (vec![Codex, Claude, Gemini], claude));
    assert_eq!(step(claude, Step::Up), None, "it is the first");
    assert_eq!(step(provider(Lanes, Gemini), Step::Down), None);
    assert_eq!(step(claude, Step::Left), None);

    let left = value(Lanes, Claude, FiveHourLeft);
    let (moved, id) = step(left, Step::Right).unwrap();
    assert_eq!(moved.items(Claude), [FiveHourReset, FiveHourLeft]);
    assert_eq!(id, left);
    assert_eq!(step(left, Step::Left), None);
    assert_eq!(step(left, Step::Up), None);

    // Down hides a value, and Up shows it again.
    let hidden = value(Hidden, Claude, FiveHourLeft);
    let (moved, id) = step(left, Step::Down).unwrap();
    assert_eq!((moved.items(Claude), id), (&[FiveHourReset][..], hidden));
    let week = value(Hidden, Claude, WeekLeft);
    let (moved, id) = step(week, Step::Up).unwrap();
    assert_eq!(moved.items(Claude), [FiveHourLeft, FiveHourReset, WeekLeft]);
    assert_eq!(id, value(Lanes, Claude, WeekLeft));
    assert_eq!(step(week, Step::Right), None);
}

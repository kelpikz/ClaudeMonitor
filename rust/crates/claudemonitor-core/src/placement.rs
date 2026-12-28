//! Pure taskbar label placement geometry.

use crate::models::{Rect, SurfaceFailureReason};

/// Place the taskbar label immediately left of `tray` within `taskbar` bounds
/// without overlapping `tray` or any visible sibling rectangle.
///
/// The algorithm vertically centers the label inside `taskbar`, merges all
/// vertically-overlapping sibling horizontal spans within `[taskbar.left, max_right]`,
/// and picks the rightmost free gap wide enough to fit `label_width`.
///
/// Returns `Err(SurfaceFailureReason::NoRoom)` when no valid non-overlapping gap exists.
pub fn place_taskbar_label(
    taskbar: Rect,
    tray: Rect,
    label_width: i32,
    label_height: i32,
    visible_siblings: &[Rect],
) -> Result<Rect, SurfaceFailureReason> {
    if label_width <= 0
        || label_height <= 0
        || taskbar.width() < label_width
        || taskbar.height() < label_height
    {
        return Err(SurfaceFailureReason::NoRoom);
    }

    let max_right = tray.left.min(taskbar.right);
    if max_right - taskbar.left < label_width {
        return Err(SurfaceFailureReason::NoRoom);
    }

    let top = taskbar.top + (taskbar.height() - label_height) / 2;
    let bottom = top + label_height;

    let blockers =
        merged_horizontal_blockers(taskbar.left, max_right, top, bottom, visible_siblings);

    let mut candidate_right = max_right;
    for (block_left, block_right) in blockers.into_iter().rev() {
        if candidate_right - block_right >= label_width {
            return Ok(Rect::new(
                candidate_right - label_width,
                top,
                candidate_right,
                bottom,
            ));
        }
        candidate_right = candidate_right.min(block_left);
    }

    if candidate_right - taskbar.left >= label_width {
        Ok(Rect::new(
            candidate_right - label_width,
            top,
            candidate_right,
            bottom,
        ))
    } else {
        Err(SurfaceFailureReason::NoRoom)
    }
}

/// Convert a screen-space rectangle into coordinates relative to `taskbar`.
pub const fn to_taskbar_relative(rect: Rect, taskbar: Rect) -> Rect {
    Rect::new(
        rect.left - taskbar.left,
        rect.top - taskbar.top,
        rect.right - taskbar.left,
        rect.bottom - taskbar.top,
    )
}

/// Collect and merge horizontal intervals of all siblings that intersect the label's row.
fn merged_horizontal_blockers(
    min_left: i32,
    max_right: i32,
    row_top: i32,
    row_bottom: i32,
    siblings: &[Rect],
) -> Vec<(i32, i32)> {
    let mut intervals: Vec<(i32, i32)> = siblings
        .iter()
        .filter(|s| {
            s.left < s.right
                && s.top < s.bottom
                && s.top < row_bottom
                && s.bottom > row_top
                && s.left < max_right
                && s.right > min_left
        })
        .map(|s| (s.left.max(min_left), s.right.min(max_right)))
        .collect();

    if intervals.is_empty() {
        return intervals;
    }

    intervals.sort_unstable_by_key(|&(left, right)| (left, right));

    let mut merged: Vec<(i32, i32)> = Vec::with_capacity(intervals.len());
    for (left, right) in intervals {
        if let Some(last) = merged.last_mut()
            && left <= last.1
        {
            last.1 = last.1.max(right);
            continue;
        }
        merged.push((left, right));
    }
    merged
}

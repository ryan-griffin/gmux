//! Daemon policy for supplemental history, independent of client retention.
use gmux_protocol::{Frame, transport::cache_row_limit};
use std::ops::Range;

// Bound extraction work even for short text. The protocol separately reserves
// enough wire bytes for maximum-length graphemes in every transmitted cell.
const MAX_CELLS: usize = 48 * 1024;

/// Prefer two screens on either side of the viewport.
pub(super) fn window(frame: Frame) -> Range<u64> {
    let cols = frame.cols as usize;
    if cols == 0 {
        return 0..0;
    }
    let count = (MAX_CELLS / cols)
        .min(cache_row_limit(cols))
        .min(frame.rows as usize * 5) as u64;
    if count < frame.rows as u64 || frame.scrollback.total <= frame.rows as u64 {
        return 0..0;
    }
    let count = count.min(frame.scrollback.total);
    let start = frame
        .scrollback
        .offset
        .saturating_sub((count - frame.rows as u64) / 2)
        .min(frame.scrollback.total.saturating_sub(count));
    start..start + count
}

/// Rows of `wanted` that scrolling can reach soon, within half a screen.
pub(super) fn margin(frame: Frame, wanted: &Range<u64>) -> Range<u64> {
    let (offset, rows) = (frame.scrollback.offset, frame.rows as u64);
    offset.saturating_sub(rows / 2).max(wanted.start)..(offset + rows + rows / 2).min(wanted.end)
}

/// Contiguous rows the client still holds after it stores a changed `view`. Its
/// cache is a ring at least as long as the prefetch `window`, so a new view
/// overwrites the rows farthest from it. New output leaves a gap between known
/// history and the view. Keep that history, so only the gap needs sending.
pub(super) fn store_view(
    cached: &Range<u64>,
    view: &Range<u64>,
    window: &Range<u64>,
) -> Range<u64> {
    let capacity = window.end - window.start;
    if view.start > cached.end {
        let start = cached.start.max(view.end.saturating_sub(capacity));
        return if start < cached.end {
            start..cached.end
        } else {
            view.clone()
        };
    }
    if cached.is_empty() || cached.start > view.end {
        return view.clone();
    }
    let mut stored = cached.start.min(view.start)..cached.end.max(view.end);
    if stored.end - stored.start > capacity {
        if view.end == stored.end {
            stored.start = stored.end - capacity;
        } else {
            stored.end = (stored.start + capacity).max(view.end);
            stored.start = stored.end - capacity;
        }
    }
    stored
}

/// The part of `wanted` to send, given the client's `cached` rows and the
/// `view` it receives anyway.
pub(super) fn missing(cached: &Range<u64>, wanted: &Range<u64>, view: &Range<u64>) -> Range<u64> {
    let missing = if cached.start <= wanted.start && cached.end >= wanted.start {
        cached.end..wanted.end
    } else if cached.end >= wanted.end && cached.start <= wanted.end {
        wanted.start..cached.start
    } else {
        wanted.clone()
    };
    if missing.end <= view.end {
        missing.start..missing.end.min(view.start)
    } else if missing.start >= view.start {
        missing.start.max(view.end)..missing.end
    } else {
        missing
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_cover_the_view_and_bound_extraction_at_every_supported_size() {
        for cols in 1..=gmux_protocol::viewport::MAX_AXIS {
            for rows in [1, 24, 1000.min(gmux_protocol::viewport::MAX_CELLS / cols)] {
                for offset in [0, 2000, 10_000 - rows] {
                    let frame = Frame {
                        cols: cols as u16,
                        rows: rows as u16,
                        scrollback: gmux_protocol::Scrollback {
                            total: 10_000,
                            offset: offset as u64,
                            len: rows as u64,
                        },
                        ..Frame::default()
                    };
                    let window = window(frame);
                    if window.is_empty() {
                        assert!(MAX_CELLS / cols < rows || cache_row_limit(cols) < rows);
                    } else {
                        let count = (window.end - window.start) as usize;
                        assert!(count <= rows * 5 && count <= cache_row_limit(cols));
                        assert!(count * cols <= MAX_CELLS);
                        assert!(window.start <= offset as u64);
                        assert!(window.end >= (offset + rows) as u64);
                        assert!(window.end <= frame.scrollback.total);
                    }
                }
            }
        }
    }
    #[test]
    fn cached_rows_survive_in_the_clients_ring() {
        let mut frame = Frame {
            cols: 80,
            rows: 24,
            ..Default::default()
        };
        let total = 1000;
        frame.scrollback.total = total;
        let mut ring = [None; 5 * 24];
        let store = |rows: Range<u64>, ring: &mut [Option<u64>]| {
            for row in rows {
                ring[(row % 120) as usize] = Some(row);
            }
        };
        let mut cached = 0..0;
        let mut noise = 1u32;
        for step in 0..5000 {
            noise ^= noise << 13;
            noise ^= noise >> 17;
            noise ^= noise << 5;
            // Mostly nearby scrolls in both directions, with occasional jumps.
            let distance = noise as u64 / 8 % 60;
            let offset = frame.scrollback.offset;
            frame.scrollback.offset = match noise % 8 {
                0 => noise as u64 / 8 % (total - 24),
                1..=4 => (offset + distance).min(total - 24),
                _ => offset.saturating_sub(distance),
            };
            let view = frame.scrollback.offset..frame.scrollback.offset + 24;
            let wanted = window(frame);
            cached = store_view(&cached, &view, &wanted);
            // Output often delays history, leaving only viewports.
            if step % 3 == 0 {
                store(missing(&cached, &wanted, &view), &mut ring);
                cached = wanted;
            }
            store(view.clone(), &mut ring);
            for row in cached.clone() {
                assert_eq!(ring[(row % 120) as usize], Some(row), "{step} {cached:?}");
            }
        }
    }
    #[test]
    fn missing_rows_exclude_the_cache_and_the_view() {
        for (cached, wanted, view, expected) in [
            (0..0, 20..120, 96..120, 20..96),     // Following output.
            (20..90, 25..125, 101..125, 90..101), // Output scrolled past the cache.
            (20..120, 20..120, 96..120, 0..0),
            (40..140, 20..120, 60..84, 20..40),  // Scrolling up.
            (0..100, 20..120, 60..84, 100..120), // Scrolling down.
            (0..0, 0..100, 0..24, 24..100),      // Oldest row.
            (0..0, 20..120, 60..84, 20..120),    // One range cannot skip the view.
        ] {
            let missing = missing(&cached, &wanted, &view);
            assert!(
                missing == expected || (missing.is_empty() && expected.is_empty()),
                "{cached:?} {wanted:?} {view:?}: {missing:?}"
            );
        }
    }
}

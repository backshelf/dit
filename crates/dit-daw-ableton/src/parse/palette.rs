//! Live's track colours, delegated to [`als::schema`].

pub(super) fn track_color(
    element: &str,
    value: i64,
    live_major: Option<u32>,
) -> Option<&'static str> {
    als::schema::track_color(element, value, live_major)
}

pub(crate) fn palette_color(index: i64) -> Option<&'static str> {
    als::schema::palette_color(index)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_color_element_indexes_the_palette_directly() {
        assert_eq!(track_color("Color", 0, Some(12)), Some("#ff94a6"));
        assert_eq!(track_color("Color", 14, None), Some("#ff3636"));
        assert_eq!(track_color("Color", 69, Some(11)), Some("#3c3c3c"));
    }

    #[test]
    fn the_palette_colour_is_the_one_a_saved_track_gets() {
        assert_eq!(palette_color(16), track_color("Color", 16, Some(12)));
        assert_eq!(palette_color(16), Some("#99724b"));
        assert_eq!(palette_color(70), None);
        assert_eq!(palette_color(-1), None);
    }

    #[test]
    fn live_10_shifts_its_color_index_numbering() {
        assert_eq!(track_color("ColorIndex", 140, Some(10)), Some("#ff94a6"));
        assert_eq!(track_color("ColorIndex", 154, Some(10)), Some("#ff3636"));
        assert_eq!(track_color("ColorIndex", 199, Some(10)), Some("#dbc300"));
        assert_eq!(track_color("ColorIndex", 278, Some(10)), Some("#85961f"));
        assert_eq!(track_color("ColorIndex", 287, Some(10)), Some("#3c3c3c"));
    }

    #[test]
    fn a_color_index_outside_live_10s_ranges_names_no_colour() {
        for value in [0, 139, 200, 277, 288] {
            assert_eq!(track_color("ColorIndex", value, Some(10)), None, "{value}");
        }
    }

    #[test]
    fn a_color_index_is_read_only_from_a_live_10_set() {
        for major in [None, Some(9), Some(11), Some(12)] {
            assert_eq!(track_color("ColorIndex", 154, major), None, "{major:?}");
        }
    }
}

//! Display names for Live's built-in devices, delegated to [`als::schema`].

pub(crate) fn display_name(element: &str) -> String {
    als::schema::device_display_name(element)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mapped_element_gets_its_ui_name() {
        assert_eq!(display_name("Eq8"), "EQ Eight");
        assert_eq!(display_name("OriginalSimpler"), "Simpler");
        assert_eq!(display_name("AutoFilter2"), "Auto Filter");
        assert_eq!(display_name("DrumGroupDevice"), "Drum Rack");
    }

    #[test]
    fn an_unmapped_element_is_split_on_capitals() {
        assert_eq!(display_name("SpectralResonator"), "Spectral Resonator");
        assert_eq!(display_name("Delay"), "Delay");
    }
}

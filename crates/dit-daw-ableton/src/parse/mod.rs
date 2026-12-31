//! Reading a set's metadata (`SetMeta`) from its decoded XML, built on [`als::xml`] and [`als::schema`].

use als::AlsError;
use dit_core::{Arrangement, DawError, SetMeta};

pub(crate) use als::xml::{Path, Tag, Visitor, decode_entities};

mod arrangement;
mod devices;
mod fields;
pub(crate) mod palette;
mod samples;
mod structure;

pub(crate) use devices::display_name as device_element_name;
pub(crate) use structure::device_display_name;

pub(crate) fn parse(doc: &[u8]) -> Result<SetMeta, DawError> {
    let mut fields = fields::Fields::default();
    let mut samples = samples::Samples::default();
    let mut structure = structure::Structure::default();
    walk(doc, &mut [&mut fields, &mut samples, &mut structure])?;

    let mut meta = SetMeta::default();
    fields.fill(&mut meta);
    samples.fill(&mut meta);
    structure.fill(&mut meta);
    Ok(meta)
}

pub(crate) fn arrangement(doc: &[u8]) -> Result<Arrangement, DawError> {
    let mut fields = fields::Fields::default();
    let mut structure = structure::Structure::default();
    let mut timeline = arrangement::Timeline::default();
    walk(doc, &mut [&mut fields, &mut structure, &mut timeline])?;

    let mut meta = SetMeta::default();
    fields.fill(&mut meta);
    structure.fill(&mut meta);
    // The diff's locator reader, so a map and a diff name the same sections.
    let locators = crate::diff_detail::extract_locators(doc);
    Ok(timeline.finish(meta, locators))
}

pub(crate) fn sample_refs(doc: &[u8]) -> Result<Vec<dit_core::SampleRef>, DawError> {
    let mut samples = samples::Samples::default();
    walk(doc, &mut [&mut samples])?;
    Ok(samples.into_refs())
}

fn walk(doc: &[u8], readers: &mut [&mut dyn Visitor]) -> Result<(), DawError> {
    als::xml::walk_bytes(doc, readers).map_err(|err| match err {
        AlsError::Malformed(msg) => DawError::Malformed(msg),
        AlsError::Corrupt(msg) => DawError::Corrupt(msg),
        AlsError::Unsupported(_) => DawError::Unsupported,
        AlsError::Io(io_err) => DawError::Malformed(io_err.to_string()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_documents_are_refused() {
        for doc in [
            "<Ableton><LiveSet></Ableton>",
            "<Ableton><LiveSet>",
            "<Ableton><LiveSet",
            "<a></b>",
            "",
            "   ",
            "just text",
        ] {
            assert!(
                matches!(parse(doc.as_bytes()), Err(DawError::Malformed(_))),
                "{doc:?}"
            );
        }
    }

    #[test]
    fn a_set_with_no_fields_reads_as_all_null_but_no_samples() {
        let meta = parse(b"<Ableton><LiveSet/></Ableton>").unwrap();
        assert_eq!(
            meta,
            SetMeta {
                sample_paths: Some(vec![]),
                ..SetMeta::default()
            }
        );
    }
}

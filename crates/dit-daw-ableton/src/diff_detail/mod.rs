//! Compact, human-readable diff of a single Ableton Live track or section part's masked XML.
//!
//! Reads two versions of one part (with `Blob` leaves substituted by `blob:<object-id>` markers) into
//! lightweight snapshots — mixer, named sends, devices with parameter values, clips with sample names and
//! MIDI note shape, resolved automation targets, routing — and reports concrete musical changes without
//! dumping raw XML.

mod compare;
mod format;
mod snapshot;
#[cfg(test)]
mod tests;

pub(crate) use compare::diff_part;
pub(crate) use format::describe;
pub(crate) use snapshot::extract_locators;

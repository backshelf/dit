//! Normalizer for AU XML plists wrapping a ZIP archive (e.g. Kilohearts Phase Plant).
//!
//! Zip-backed plugins re-zip identical state on every Live save with current wall-clock DOS
//! timestamps in local file headers and central directory headers. We hash each entry's name,
//! compression method, CRC-32, sizes, non-timestamp extra fields, and compressed payload bytes
//! while stripping DOS mod time/date and timestamp extra fields (`0x5455` UT, `0x000a` NTFS,
//! `0x5855` Info-ZIP Unix).

use sha2::{Digest, Sha256};

use super::{
    BlobContext, BlobNormalizer, PlistHashAction, PlistValueKind, decode_base64, hash_plist_with,
    update_len_prefixed,
};

const LOCAL_FILE_SIG: [u8; 4] = [0x50, 0x4b, 0x03, 0x04];
const CENTRAL_DIR_SIG: [u8; 4] = [0x50, 0x4b, 0x01, 0x02];
const EOCD_SIG: [u8; 4] = [0x50, 0x4b, 0x05, 0x06];

const EXTRA_EXTENDED_TIMESTAMP: u16 = 0x5455;
const EXTRA_NTFS: u16 = 0x000a;
const EXTRA_UNIX_UID_GID: u16 = 0x5855;

pub(super) struct PlistZipNormalizer;

impl BlobNormalizer for PlistZipNormalizer {
    fn normalize(&self, ctx: &BlobContext<'_>) -> Option<[u8; 32]> {
        if let Some(entries) = ctx.plist {
            let mut normalized_any = false;
            let mut digests: Vec<Option<[u8; 32]>> = Vec::with_capacity(entries.len());
            for entry in entries {
                if entry.kind == PlistValueKind::Data
                    && let Some(bytes) = decode_base64(&entry.value)
                    && is_zip(&bytes)
                {
                    let digest = normalize_zip(&bytes)?;
                    digests.push(Some(digest));
                    normalized_any = true;
                } else {
                    digests.push(None);
                }
            }
            if !normalized_any {
                return None;
            }
            let mut iter = digests.into_iter();
            return Some(hash_plist_with(
                b"dit:blob:plist_zip:v1",
                entries,
                |_| match iter.next().flatten() {
                    Some(digest) => PlistHashAction::ReplaceDigest(digest),
                    None => PlistHashAction::KeepRaw,
                },
            ));
        }

        is_zip(ctx.decoded)
            .then(|| normalize_zip(ctx.decoded))
            .flatten()
    }
}

fn is_zip(bytes: &[u8]) -> bool {
    bytes.starts_with(&LOCAL_FILE_SIG) || bytes.starts_with(&EOCD_SIG)
}

fn u16_le(bytes: &[u8], at: usize) -> Option<u16> {
    let slice: [u8; 2] = bytes.get(at..at + 2)?.try_into().ok()?;
    Some(u16::from_le_bytes(slice))
}

fn u32_le(bytes: &[u8], at: usize) -> Option<u32> {
    let slice: [u8; 4] = bytes.get(at..at + 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(slice))
}

/// Finds the End of Central Directory record by scanning backwards from the end of `zip`
/// (up to the 64 KiB max ZIP comment length).
fn find_eocd(zip: &[u8]) -> Option<usize> {
    if zip.len() < 22 {
        return None;
    }
    let min_pos = zip.len().saturating_sub(22 + u16::MAX as usize);
    for pos in (min_pos..=zip.len() - 22).rev() {
        if zip[pos..pos + 4] == EOCD_SIG {
            let comment_len = u16_le(zip, pos + 20)? as usize;
            if pos + 22 + comment_len == zip.len() {
                return Some(pos);
            }
        }
    }
    None
}

fn hash_non_timestamp_extra(hasher: &mut Sha256, extra: &[u8]) {
    let mut pos = 0;
    while pos + 4 <= extra.len() {
        let Some(header_id) = u16_le(extra, pos) else {
            break;
        };
        let Some(data_len) = u16_le(extra, pos + 2).map(usize::from) else {
            break;
        };
        let end = pos + 4 + data_len;
        if end > extra.len() {
            // Malformed trailing extra field: include remaining raw bytes rather than silently dropping.
            update_len_prefixed(hasher, &extra[pos..]);
            break;
        }
        if !matches!(
            header_id,
            EXTRA_EXTENDED_TIMESTAMP | EXTRA_NTFS | EXTRA_UNIX_UID_GID
        ) {
            hasher.update(header_id.to_le_bytes());
            update_len_prefixed(hasher, &extra[pos + 4..end]);
        }
        pos = end;
    }
}

fn normalize_zip(zip: &[u8]) -> Option<[u8; 32]> {
    let eocd = find_eocd(zip)?;
    let entry_count = u16_le(zip, eocd + 10)? as usize;
    let cd_size = u32_le(zip, eocd + 12)? as usize;
    let cd_offset = u32_le(zip, eocd + 16)? as usize;
    // Decline ZIP64 sentinel archives so we never misparse 64-bit offsets/sizes.
    if entry_count == u16::MAX as usize
        || cd_size == u32::MAX as usize
        || cd_offset == u32::MAX as usize
    {
        return None;
    }
    let cd_end = cd_offset.checked_add(cd_size)?;
    if cd_end > eocd {
        return None;
    }

    let mut hasher = Sha256::new();
    hasher.update(b"dit:blob:zip:v1");
    hasher.update((entry_count as u64).to_le_bytes());

    let mut pos = cd_offset;
    for _ in 0..entry_count {
        if pos.checked_add(46)? > cd_end || zip.get(pos..pos + 4)? != CENTRAL_DIR_SIG {
            return None;
        }
        let flags = u16_le(zip, pos + 8)?;
        let method = u16_le(zip, pos + 10)?;
        // Bytes pos+12..pos+16 are DOS mod_time + mod_date — intentionally skipped.
        let crc32 = u32_le(zip, pos + 16)?;
        let comp_size = u32_le(zip, pos + 20)? as usize;
        let uncomp_size = u32_le(zip, pos + 24)? as usize;
        let name_len = u16_le(zip, pos + 28)? as usize;
        let extra_len = u16_le(zip, pos + 30)? as usize;
        let comment_len = u16_le(zip, pos + 32)? as usize;
        let local_offset = u32_le(zip, pos + 42)? as usize;

        if comp_size == u32::MAX as usize
            || uncomp_size == u32::MAX as usize
            || local_offset == u32::MAX as usize
        {
            return None;
        }

        let name_start = pos + 46;
        let extra_start = name_start.checked_add(name_len)?;
        let comment_start = extra_start.checked_add(extra_len)?;
        let next_pos = comment_start.checked_add(comment_len)?;
        if next_pos > cd_end {
            return None;
        }
        let name = &zip[name_start..extra_start];
        let cd_extra = &zip[extra_start..comment_start];
        let comment = &zip[comment_start..next_pos];

        // Verify and locate compressed payload via Local File Header.
        if local_offset.checked_add(30)? > cd_offset
            || zip.get(local_offset..local_offset + 4)? != LOCAL_FILE_SIG
        {
            return None;
        }
        let local_name_len = u16_le(zip, local_offset + 26)? as usize;
        let local_extra_len = u16_le(zip, local_offset + 28)? as usize;
        let local_extra_start = local_offset.checked_add(30)?.checked_add(local_name_len)?;
        let data_start = local_extra_start.checked_add(local_extra_len)?;
        let data_end = data_start.checked_add(comp_size)?;
        if data_end > cd_offset {
            return None;
        }
        let local_extra = &zip[local_extra_start..data_start];
        let payload = &zip[data_start..data_end];

        update_len_prefixed(&mut hasher, name);
        hasher.update(flags.to_le_bytes());
        hasher.update(method.to_le_bytes());
        hasher.update(crc32.to_le_bytes());
        hasher.update((comp_size as u64).to_le_bytes());
        hasher.update((uncomp_size as u64).to_le_bytes());
        hash_non_timestamp_extra(&mut hasher, cd_extra);
        hash_non_timestamp_extra(&mut hasher, local_extra);
        update_len_prefixed(&mut hasher, comment);
        update_len_prefixed(&mut hasher, payload);

        pos = next_pos;
    }

    if pos != cd_end {
        return None;
    }

    let comment_len = u16_le(zip, eocd + 20)? as usize;
    update_len_prefixed(&mut hasher, &zip[eocd + 22..eocd + 22 + comment_len]);
    Some(hasher.finalize().into())
}

#[cfg(test)]
mod tests {
    use sha2::{Digest, Sha256};

    use crate::blob_norm::{blob_diff_digest, encode_base64, encode_hex_blob};

    struct ZipTestEntry<'a> {
        name: &'a str,
        data: &'a [u8],
        dos_time: u16,
        dos_date: u16,
        unix_mtime: Option<u32>,
    }

    /// Builds a minimal stored (method 0) ZIP archive with configurable DOS time/date and optional UT extra.
    fn make_zip(entries: &[ZipTestEntry<'_>]) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut cd = Vec::new();
        for entry in entries {
            let ZipTestEntry {
                name,
                data,
                dos_time,
                dos_date,
                unix_mtime,
            } = *entry;
            let local_offset = buf.len() as u32;
            let crc = simple_crc32(data);
            let mut extra = Vec::new();
            if let Some(mtime) = unix_mtime {
                extra.extend_from_slice(&0x5455u16.to_le_bytes());
                extra.extend_from_slice(&5u16.to_le_bytes());
                extra.push(1u8); // mtime present
                extra.extend_from_slice(&mtime.to_le_bytes());
            }

            // Local file header
            buf.extend_from_slice(&[0x50, 0x4b, 0x03, 0x04]);
            buf.extend_from_slice(&20u16.to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes());
            buf.extend_from_slice(&dos_time.to_le_bytes());
            buf.extend_from_slice(&dos_date.to_le_bytes());
            buf.extend_from_slice(&crc.to_le_bytes());
            buf.extend_from_slice(&(data.len() as u32).to_le_bytes());
            buf.extend_from_slice(&(data.len() as u32).to_le_bytes());
            buf.extend_from_slice(&(name.len() as u16).to_le_bytes());
            buf.extend_from_slice(&(extra.len() as u16).to_le_bytes());
            buf.extend_from_slice(name.as_bytes());
            buf.extend_from_slice(&extra);
            buf.extend_from_slice(data);

            // Central directory entry
            cd.extend_from_slice(&[0x50, 0x4b, 0x01, 0x02]);
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&dos_time.to_le_bytes());
            cd.extend_from_slice(&dos_date.to_le_bytes());
            cd.extend_from_slice(&crc.to_le_bytes());
            cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(name.len() as u16).to_le_bytes());
            cd.extend_from_slice(&(extra.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&local_offset.to_le_bytes());
            cd.extend_from_slice(name.as_bytes());
            cd.extend_from_slice(&extra);
        }

        let cd_offset = buf.len() as u32;
        buf.extend_from_slice(&cd);
        // EOCD
        buf.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        buf.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        buf.extend_from_slice(&(cd.len() as u32).to_le_bytes());
        buf.extend_from_slice(&cd_offset.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf
    }

    fn simple_crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for &b in bytes {
            crc ^= u32::from(b);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xedb8_8320 & mask);
            }
        }
        !crc
    }

    fn au_plist(zip: &[u8]) -> Vec<u8> {
        let xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <plist version=\"1.0\"><dict>\
             <key>data</key><data>{}</data>\
             <key>name</key><string>Phase Plant</string>\
             </dict></plist>",
            encode_base64(zip)
        );
        encode_hex_blob(xml.as_bytes())
    }

    #[test]
    fn identical_zip_files_with_different_timestamps_normalize_identically() {
        let z1 = make_zip(&[ZipTestEntry {
            name: "state.json",
            data: br#"{"cutoff":0.5}"#,
            dos_time: 0x1234,
            dos_date: 0x5678,
            unix_mtime: Some(1000),
        }]);
        let z2 = make_zip(&[ZipTestEntry {
            name: "state.json",
            data: br#"{"cutoff":0.5}"#,
            dos_time: 0x9999,
            dos_date: 0xabcd,
            unix_mtime: Some(2000),
        }]);
        assert_ne!(z1, z2);
        assert_eq!(
            blob_diff_digest(Some("Buffer"), &au_plist(&z1)),
            blob_diff_digest(Some("Buffer"), &au_plist(&z2))
        );
    }

    #[test]
    fn changing_one_byte_of_zip_payload_changes_digest() {
        let z1 = make_zip(&[ZipTestEntry {
            name: "state.json",
            data: br#"{"cutoff":0.5}"#,
            dos_time: 0x1234,
            dos_date: 0x5678,
            unix_mtime: None,
        }]);
        let z2 = make_zip(&[ZipTestEntry {
            name: "state.json",
            data: br#"{"cutoff":0.6}"#,
            dos_time: 0x1234,
            dos_date: 0x5678,
            unix_mtime: None,
        }]);
        assert_ne!(
            blob_diff_digest(Some("Buffer"), &au_plist(&z1)),
            blob_diff_digest(Some("Buffer"), &au_plist(&z2))
        );
    }

    #[test]
    fn corrupt_zip_falls_back_cleanly_to_raw_sha256() {
        let bad_zip = b"PK\x03\x04truncated-garbage";
        let blob = au_plist(bad_zip);
        let expected: [u8; 32] = Sha256::digest(&blob).into();
        assert_eq!(blob_diff_digest(Some("Buffer"), &blob), expected);
    }
}

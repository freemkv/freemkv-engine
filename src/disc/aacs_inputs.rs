//! Reads the Media Key Block of a disc.

use super::Disc;
use crate::error::Result;
use crate::sector::SectorSource;
use crate::udf;

impl Disc {
    /// Reads the AACS MKB's real record stream — NOT its ~128 MiB zero padding. Reads a bounded
    /// prefix (4 MiB holds a real MKB, ~4 MB on a UHD) and walks the record headers: a stream
    /// the prefix cuts is re-read with room for the record it cuts, never returned short. Also
    /// avoids the read_file MAX_FILE_BYTES cap.
    pub(super) fn read_mkb_content(
        reader: &mut dyn SectorSource,
        udf_fs: &udf::UdfFs,
    ) -> Result<Vec<u8>> {
        const START_BYTES: usize = 4 * 1024 * 1024;
        const MAX_BYTES: usize = 64 * 1024 * 1024;
        let mut want = START_BYTES;
        loop {
            let buf = crate::aacs::read_first(
                &crate::aacs::role_paths(udf_fs, crate::aacs::AacsRole::Mkb),
                |p| Ok(udf_fs.read_file_prefix(reader, p, want)?),
            )?;
            // Done when the walk ended inside `buf`, `buf` is the whole file, or the cap is
            // reached. A first record that frames nothing ends it too: more bytes do not
            // change its header.
            let need = crate::aacs::mkb::mkb_prefix_end(&buf).err();
            let Some(need) = need.filter(|_| buf.len() >= want && want < MAX_BYTES) else {
                // The prefix buffer is sized for the padded file; release the unused capacity.
                let mut mkb = crate::aacs::mkb::trim_mkb(buf);
                mkb.shrink_to_fit();
                return Ok(mkb);
            };
            want = (want * 2).max(need).min(MAX_BYTES);
        }
    }
}

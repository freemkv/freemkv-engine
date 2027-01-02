use freemkv_engine::SectorSource;
use freemkv_engine::error::Result;

/// A disc whose reads a closure answers. See [`fn_reader`].
pub struct FnReader<F> {
    sectors: u32,
    read: F,
}

/// A disc of `sectors` sectors. `read(lba, count, buf)` answers each read; `buf` is cut to the
/// `count` sectors asked for.
pub fn fn_reader<F>(sectors: u32, read: F) -> FnReader<F>
where
    F: FnMut(u32, u16, &mut [u8]) -> Result<()> + Send,
{
    FnReader { sectors, read }
}

impl<F> SectorSource for FnReader<F>
where
    F: FnMut(u32, u16, &mut [u8]) -> Result<()> + Send,
{
    fn read_sectors(&mut self, lba: u32, count: u16, buf: &mut [u8], _: bool) -> Result<usize> {
        let n = count as usize * 2048;
        (self.read)(lba, count, &mut buf[..n])?;
        Ok(n)
    }

    fn capacity_sectors(&self) -> u32 {
        self.sectors
    }
}

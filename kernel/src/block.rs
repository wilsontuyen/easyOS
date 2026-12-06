pub const SECTOR_SIZE: usize = 512;
pub type Sector = [u8; SECTOR_SIZE];

pub trait BlockDevice {
    fn sectors(&self) -> u64;
    fn read(&mut self, lba: u64, buffer: &mut Sector) -> Result<(), &'static str>;
    fn write(&mut self, lba: u64, buffer: &Sector) -> Result<(), &'static str>;
    fn flush(&mut self) -> Result<(), &'static str>;
}

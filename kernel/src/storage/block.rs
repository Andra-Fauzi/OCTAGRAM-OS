use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use spin::Mutex;

pub const SECTOR_SIZE: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockError {
    InvalidBuffer,
    OutOfRange,
    NotReady,
    Unsupported,
    AlreadyExists,
    Io,
    ReadOnly,
}

pub trait BlockDevice: Send + Sync {
    fn name(&self) -> &str;
    fn sector_count(&self) -> u64;
    fn read_sectors(&self, lba: u64, buffer: &mut [u8]) -> Result<(), BlockError>;
    fn write_sectors(&self, lba: u64, buffer: &[u8]) -> Result<(), BlockError>;
}

pub type BlockDeviceRef = Arc<dyn BlockDevice>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockDeviceInfo {
    pub name: String,
    pub sectors: u64,
}


/// Requests of at most this many sectors (4 KiB) are served from the read
/// cache. Larger requests are streaming transfers (image building, bulk file
/// copies) and go straight to the device so they cannot flush the metadata.
const CACHE_MAX_SECTORS: usize = 8;
/// Direct-mapped slots. 512 x 4 KiB = 2 MiB of the fixed kernel heap, allocated
/// lazily as blocks are first read.
const CACHE_SLOTS: usize = 512;
/// Print a progress line on the serial console every this many cached-size
/// device reads, so a long bulk read (loading a large executable, for example)
/// is visibly progressing in the boot log instead of looking hung.
const STATS_INTERVAL: u64 = 8192;

struct CacheEntry {
    lba: u64,
    data: Vec<u8>,
}

struct ReadCache {
    slots: Vec<Option<CacheEntry>>,
    hits: u64,
    misses: u64,
}

impl ReadCache {
    fn new() -> Self {
        let mut slots = Vec::new();
        // If even this small table cannot be allocated the cache stays empty
        // and every request is forwarded to the device unchanged.
        if slots.try_reserve_exact(CACHE_SLOTS).is_ok() {
            slots.extend((0..CACHE_SLOTS).map(|_| None));
        }
        Self { slots, hits: 0, misses: 0 }
    }

    fn slot_index(&self, lba: u64) -> Option<usize> {
        if self.slots.is_empty() {
            return None;
        }
        Some(((lba / CACHE_MAX_SECTORS as u64) % self.slots.len() as u64) as usize)
    }

    fn lookup(&self, lba: u64, buffer: &mut [u8]) -> bool {
        let Some(slot) = self.slot_index(lba) else {
            return false;
        };
        match &self.slots[slot] {
            Some(entry) if entry.lba == lba && entry.data.len() == buffer.len() => {
                buffer.copy_from_slice(&entry.data);
                true
            }
            _ => false,
        }
    }

    fn insert(&mut self, lba: u64, data: &[u8]) {
        let Some(slot) = self.slot_index(lba) else {
            return;
        };
        if let Some(entry) = &mut self.slots[slot] {
            if entry.data.len() == data.len() {
                entry.lba = lba;
                entry.data.copy_from_slice(data);
                return;
            }
        }
        let mut copy = Vec::new();
        if copy.try_reserve_exact(data.len()).is_err() {
            self.slots[slot] = None;
            return;
        }
        copy.extend_from_slice(data);
        self.slots[slot] = Some(CacheEntry { lba, data: copy });
    }

    /// Drop every cached entry that overlaps [lba, lba + sectors).
    fn invalidate(&mut self, lba: u64, sectors: u64) {
        if self.slots.is_empty() || sectors == 0 {
            return;
        }
        let per_line = CACHE_MAX_SECTORS as u64;
        let end = lba.saturating_add(sectors);
        let first_line = lba.saturating_sub(per_line - 1) / per_line;
        let last_line = (end - 1) / per_line;
        let slot_count = self.slots.len() as u64;
        if last_line - first_line + 1 >= slot_count {
            for slot in self.slots.iter_mut() {
                *slot = None;
            }
            return;
        }
        for line in first_line..=last_line {
            let slot = (line % slot_count) as usize;
            let overlaps = self.slots[slot].as_ref().is_some_and(|entry| {
                let entry_end = entry.lba + (entry.data.len() / SECTOR_SIZE) as u64;
                entry.lba < end && lba < entry_end
            });
            if overlaps {
                self.slots[slot] = None;
            }
        }
    }
}

/// Write-through read cache in front of an internal disk.
///
/// The EXT2 driver re-reads the same group descriptors, bitmaps, indirect
/// blocks and directory blocks for every data block and every path lookup, and
/// a single AHCI command is expensive under emulation. Streaming a 140 MiB
/// rustc out of the root filesystem therefore cost several hundred thousand
/// device commands. Caching the small metadata reads here turns almost all of
/// them into memory copies without changing the filesystem code.
///
/// Writes go to the device first and then invalidate every overlapping entry,
/// so the cache never holds data older than the medium. The lock is held across
/// the device access, which keeps a cached read from interleaving with a write.
pub struct CachedBlockDevice {
    inner: BlockDeviceRef,
    cache: Mutex<ReadCache>,
}

impl CachedBlockDevice {
    pub fn new(inner: BlockDeviceRef) -> Self {
        Self { inner, cache: Mutex::new(ReadCache::new()) }
    }
}

impl BlockDevice for CachedBlockDevice {
    fn name(&self) -> &str { self.inner.name() }
    fn sector_count(&self) -> u64 { self.inner.sector_count() }

    fn read_sectors(&self, lba: u64, buffer: &mut [u8]) -> Result<(), BlockError> {
        if buffer.is_empty()
            || buffer.len() % SECTOR_SIZE != 0
            || buffer.len() > CACHE_MAX_SECTORS * SECTOR_SIZE
        {
            return self.inner.read_sectors(lba, buffer);
        }
        let mut cache = self.cache.lock();
        if cache.lookup(lba, buffer) {
            cache.hits += 1;
            return Ok(());
        }
        self.inner.read_sectors(lba, buffer)?;
        cache.insert(lba, buffer);
        cache.misses += 1;
        if cache.misses % STATS_INTERVAL == 0 {
            let line = alloc::format!(
                "[blockcache] {}: {} device reads, {} cache hits\n",
                self.inner.name(), cache.misses, cache.hits
            );
            crate::drivers::serial::write_str(&line);
        }
        Ok(())
    }

    fn write_sectors(&self, lba: u64, buffer: &[u8]) -> Result<(), BlockError> {
        let mut cache = self.cache.lock();
        let result = self.inner.write_sectors(lba, buffer);
        // Invalidate even when the write failed: the medium may be partly written.
        cache.invalidate(lba, buffer.len().div_ceil(SECTOR_SIZE) as u64);
        result
    }
}

/// Internal SATA disks get a read cache. Removable USB storage does not: the
/// medium can change underneath the kernel and is not on the boot-critical path.
fn wants_read_cache(name: &str) -> bool {
    name.starts_with("sata")
}

/// Disks an installer may erase and write. Internal SATA/AHCI stays the default
/// target, and USB mass storage is accepted so an installation can live on a
/// flash drive. NVMe has no driver yet, so it is not offered.
pub fn is_install_target(name: &str) -> bool {
    name.starts_with("sata") || name.starts_with("usb")
}

static DEVICES: Mutex<Vec<BlockDeviceRef>> = Mutex::new(Vec::new());

pub fn register(device: BlockDeviceRef) -> Result<(), BlockError> {
    let mut devices = DEVICES.lock();
    if devices
        .iter()
        .any(|current| current.name() == device.name())
    {
        return Err(BlockError::AlreadyExists);
    }
    let device: BlockDeviceRef = if wants_read_cache(device.name()) {
        Arc::new(CachedBlockDevice::new(device))
    } else {
        device
    };
    devices.push(device);
    Ok(())
}

pub fn unregister(name: &str) -> Option<BlockDeviceRef> {
    let mut devices = DEVICES.lock();
    let index = devices.iter().position(|device| device.name() == name)?;
    Some(devices.remove(index))
}

pub fn get(name: &str) -> Option<BlockDeviceRef> {
    DEVICES
        .lock()
        .iter()
        .find(|device| device.name() == name)
        .cloned()
}

pub fn list() -> Vec<BlockDeviceInfo> {
    DEVICES
        .lock()
        .iter()
        .map(|device| BlockDeviceInfo {
            name: device.name().to_string(),
            sectors: device.sector_count(),
        })
        .collect()
}

use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use crate::fs::{
    DirectoryEntry, FileSystem, FsError, Metadata, NodeType, current_timestamp, decode_path_bytes,
    encode_path_bytes, normalize_path,
};

use spin::Mutex;

use super::block::{BlockDevice, BlockDeviceRef, SECTOR_SIZE};

const EXT2_MAGIC: u16 = 0xEF53;
const EXT2_SUPERBLOCK_OFFSET: u64 = 1024;
const EXT2_SUPERBLOCK_SIZE: usize = 1024;
const EXT2_ROOT_INODE: u32 = 2;
const EXT2_GOOD_OLD_INODE_SIZE: usize = 128;
const EXT2_GROUP_DESC_SIZE: usize = 32;
const EXT2_INODE_POINTERS_OFFSET: usize = 40;
const EXT2_DIRECT_BLOCKS: usize = 12;
const EXT2_FILETYPE_FEATURE: u32 = 0x0002;
const EXT2_JOURNAL_FEATURE: u32 = 0x0004;
const EXT2_ALLOWED_INCOMPAT: u32 = EXT2_FILETYPE_FEATURE;
const EXT2_ALLOWED_RO_COMPAT: u32 = 0x0003;
const EXT2_INDEX_FL: u32 = 0x0000_1000;
const EXT2_FT_REG_FILE: u8 = 1;
const EXT2_FT_DIR: u8 = 2;
const EXT2_FT_SYMLINK: u8 = 7;
const MAX_GROUPS: u32 = 65_536;
const MAX_FILE_NAME: usize = 255;
/// Jumlah blok metadata yang disimpan di cache blok. 256 x 4 KiB = 1 MiB.
const BLOCK_CACHE_ENTRIES: usize = 256;
/// Batas satu pembacaan berurutan: 32 blok x 4 KiB = 128 KiB per perintah DMA.
const READ_RUN_BLOCKS: usize = 32;

struct Superblock {
    block_size: usize,
    blocks_count: u32,
    inodes_count: u32,
    first_data_block: u32,
    blocks_per_group: u32,
    inodes_per_group: u32,
    inode_size: usize,
    first_inode: u32,
    groups_count: u32,
    feature_compat: u32,
    feature_incompat: u32,
    feature_ro_compat: u32,
    reserved_gdt_blocks: u16,
    group_desc_block: u32,
}

struct Inode {
    bytes: Vec<u8>,
}

#[derive(Clone)]
struct DirectoryRecord {
    inode: u32,
    name: String,
    file_type: u8,
    block_index: usize,
    offset: usize,
    record_length: usize,
}

pub struct Ext2 {
    device: BlockDeviceRef,
    partition_start: u64,
    partition_sectors: u64,
    superblock: Superblock,
    cache: Mutex<BlockCache>,
}

/// Cache blok direct-mapped untuk metadata EXT2.
///
/// Membaca satu blok file melewati inode table, group descriptor, dan block
/// bitmap; menelusuri blok doubly-indirect menambah dua blok lagi. Tanpa cache
/// itu berarti sekitar enam perintah disk untuk setiap 4 KiB file, sehingga
/// memuat executable statis besar (rustc) butuh waktu sangat lama.
struct BlockCache {
    block_size: usize,
    tags: Vec<u32>,
    data: Vec<u8>,
}

impl BlockCache {
    fn new(block_size: usize) -> Self {
        Self {
            block_size,
            tags: vec![u32::MAX; BLOCK_CACHE_ENTRIES],
            data: vec![0; block_size * BLOCK_CACHE_ENTRIES],
        }
    }

    fn slot(&self, block: u32) -> usize {
        block as usize % BLOCK_CACHE_ENTRIES
    }

    fn get(&self, block: u32) -> Option<&[u8]> {
        let slot = self.slot(block);
        if self.tags[slot] != block {
            return None;
        }
        let start = slot * self.block_size;
        Some(&self.data[start..start + self.block_size])
    }

    fn insert(&mut self, block: u32, bytes: &[u8]) {
        if bytes.len() != self.block_size {
            return;
        }
        let slot = self.slot(block);
        let start = slot * self.block_size;
        self.tags[slot] = block;
        self.data[start..start + self.block_size].copy_from_slice(bytes);
    }
}

impl Ext2 {
    /// Format a fresh EXT2 filesystem using 4 KiB blocks, sparse superblocks,
    /// 128-byte inodes and the file-type directory feature. Journaling and
    /// extents are deliberately disabled to match this kernel's EXT2 reader.
    pub fn format(device: &dyn BlockDevice) -> Result<(), FsError> {
        Self::format_with_progress(device, |_, _| {})
    }

    /// Format EXT2 and report real bytes written after every successful device write.
    pub fn format_with_progress(
        device: &dyn BlockDevice,
        mut on_progress: impl FnMut(u64, u64),
    ) -> Result<(), FsError> {
        const BLOCK_SIZE: usize = 4096;
        const SECTORS_PER_BLOCK: u64 = (BLOCK_SIZE / SECTOR_SIZE) as u64;
        const BLOCKS_PER_GROUP: u32 = 32_768;
        const INODES_PER_GROUP: u32 = 8_192;
        const INODE_SIZE: usize = EXT2_GOOD_OLD_INODE_SIZE;
        const INODE_TABLE_BLOCKS: u32 =
            (INODES_PER_GROUP * INODE_SIZE as u32).div_ceil(BLOCK_SIZE as u32);
        const MIN_BLOCKS: u64 = 1024;

        let available_blocks = device.sector_count() / SECTORS_PER_BLOCK;
        if available_blocks < MIN_BLOCKS {
            return Err(FsError::Unsupported);
        }
        let available_blocks = available_blocks.min(u32::MAX as u64);
        let full_groups = available_blocks / BLOCKS_PER_GROUP as u64;
        let remainder = available_blocks % BLOCKS_PER_GROUP as u64;

        let mut group_count = full_groups.max(1);
        let candidate_groups = if full_groups == 0 {
            1
        } else {
            full_groups.saturating_add(if remainder > 0 { 1 } else { 0 })
        };
        let candidate_gdt_blocks =
            (candidate_groups * EXT2_GROUP_DESC_SIZE as u64).div_ceil(BLOCK_SIZE as u64);
        let candidate_group_index = full_groups.min(u32::MAX as u64) as u32;
        let candidate_prefix = if format_has_backup_superblock(candidate_group_index) {
            1 + candidate_gdt_blocks
        } else {
            0
        };
        let candidate_metadata = candidate_prefix + 2 + INODE_TABLE_BLOCKS as u64;
        let include_partial_group = remainder > 0 && remainder > candidate_metadata;
        if include_partial_group {
            group_count = candidate_groups;
        }

        let blocks_count_u64 = if full_groups == 0 {
            available_blocks
        } else if include_partial_group {
            full_groups * BLOCKS_PER_GROUP as u64 + remainder
        } else {
            full_groups * BLOCKS_PER_GROUP as u64
        };
        if group_count == 0 || group_count > MAX_GROUPS as u64 || blocks_count_u64 > u32::MAX as u64
        {
            return Err(FsError::Unsupported);
        }
        let blocks_count = blocks_count_u64 as u32;
        let groups_count = group_count as u32;
        let gdt_bytes = group_count
            .checked_mul(EXT2_GROUP_DESC_SIZE as u64)
            .ok_or(FsError::Unsupported)?;
        let gdt_blocks = gdt_bytes.div_ceil(BLOCK_SIZE as u64) as u32;
        let inode_count = groups_count
            .checked_mul(INODES_PER_GROUP)
            .ok_or(FsError::Unsupported)?;

        let backup_group_count = (0..groups_count)
            .filter(|group| format_has_backup_superblock(*group))
            .count() as u64;
        let metadata_blocks_per_group = 2u64 + INODE_TABLE_BLOCKS as u64;
        let total_write_blocks = (groups_count as u64)
            .checked_mul(metadata_blocks_per_group)
            .and_then(|blocks| {
                backup_group_count
                    .checked_mul(1 + gdt_blocks as u64)
                    .and_then(|backup_blocks| blocks.checked_add(backup_blocks))
            })
            .and_then(|blocks| blocks.checked_add(2))
            .ok_or(FsError::Unsupported)?;
        let total_write_bytes = total_write_blocks
            .checked_mul(BLOCK_SIZE as u64)
            .ok_or(FsError::Unsupported)?;
        let mut progress = FormatProgress::new(total_write_bytes, &mut on_progress);
        progress.report();

        let mut group_descriptors = vec![0u8; gdt_blocks as usize * BLOCK_SIZE];
        let mut free_blocks_total = 0u32;
        let mut free_inodes_total = 0u32;
        let mut root_data_block = None;
        let mut root_inode_table = None;

        for group in 0..groups_count {
            let group_start = group
                .checked_mul(BLOCKS_PER_GROUP)
                .ok_or(FsError::Unsupported)?;
            let valid_blocks = blocks_count
                .saturating_sub(group_start)
                .min(BLOCKS_PER_GROUP);
            let has_backup = format_has_backup_superblock(group);
            let prefix = if has_backup { 1 + gdt_blocks } else { 0 };
            let block_bitmap = group_start + prefix;
            let inode_bitmap = block_bitmap + 1;
            let inode_table = inode_bitmap + 1;
            let metadata_end = inode_table
                .checked_add(INODE_TABLE_BLOCKS)
                .ok_or(FsError::Unsupported)?;
            let reserved_blocks = metadata_end - group_start;
            let root_block = if group == 0 { Some(metadata_end) } else { None };
            let blocks_used = reserved_blocks + if root_block.is_some() { 1 } else { 0 };
            if blocks_used >= valid_blocks {
                return Err(FsError::Unsupported);
            }

            let free_blocks = (valid_blocks - blocks_used) as u16;
            let used_inodes = if group == 0 { 10u16 } else { 0u16 };
            let free_inodes = (INODES_PER_GROUP as u16)
                .checked_sub(used_inodes)
                .ok_or(FsError::InvalidData)?;
            free_blocks_total = free_blocks_total
                .checked_add(free_blocks as u32)
                .ok_or(FsError::Unsupported)?;
            free_inodes_total = free_inodes_total
                .checked_add(free_inodes as u32)
                .ok_or(FsError::Unsupported)?;

            let descriptor_offset = group as usize * EXT2_GROUP_DESC_SIZE;
            write_u32(&mut group_descriptors, descriptor_offset, block_bitmap)?;
            write_u32(&mut group_descriptors, descriptor_offset + 4, inode_bitmap)?;
            write_u32(&mut group_descriptors, descriptor_offset + 8, inode_table)?;
            write_u16(&mut group_descriptors, descriptor_offset + 12, free_blocks)?;
            write_u16(&mut group_descriptors, descriptor_offset + 14, free_inodes)?;
            write_u16(
                &mut group_descriptors,
                descriptor_offset + 16,
                if group == 0 { 1 } else { 0 },
            )?;

            let mut block_map = vec![0u8; BLOCK_SIZE];
            for bit in 0..reserved_blocks as usize {
                block_map[bit / 8] |= 1 << (bit % 8);
            }
            if let Some(root_block) = root_block {
                let bit = (root_block - group_start) as usize;
                block_map[bit / 8] |= 1 << (bit % 8);
                root_data_block = Some(root_block);
                root_inode_table = Some(inode_table);
            }
            for bit in valid_blocks as usize..BLOCKS_PER_GROUP as usize {
                block_map[bit / 8] |= 1 << (bit % 8);
            }
            write_format_block(
                device,
                blocks_count,
                BLOCK_SIZE,
                block_bitmap,
                &block_map,
                &mut progress,
            )?;

            let mut inode_map = vec![0u8; BLOCK_SIZE];
            if group == 0 {
                // Inodes 1..=10 are reserved by the EXT2 format; inode 2 is /.
                for bit in 0..10usize {
                    inode_map[bit / 8] |= 1 << (bit % 8);
                }
            }
            write_format_block(
                device,
                blocks_count,
                BLOCK_SIZE,
                inode_bitmap,
                &inode_map,
                &mut progress,
            )?;

            // Initialize the inode table so unused inode records cannot expose
            // stale data from a disk that previously held another filesystem.
            write_format_zero_blocks(
                device,
                blocks_count,
                BLOCK_SIZE,
                inode_table,
                INODE_TABLE_BLOCKS,
                &mut progress,
            )?;
        }

        let root_data_block = root_data_block.ok_or(FsError::InvalidData)?;
        let root_inode_table = root_inode_table.ok_or(FsError::InvalidData)?;

        let mut superblock = [0u8; EXT2_SUPERBLOCK_SIZE];
        write_u32(&mut superblock, 0, inode_count)?;
        write_u32(&mut superblock, 4, blocks_count)?;
        write_u32(&mut superblock, 8, blocks_count / 20)?;
        write_u32(&mut superblock, 12, free_blocks_total)?;
        write_u32(&mut superblock, 16, free_inodes_total)?;
        write_u32(&mut superblock, 20, 0)?; // first_data_block for 4 KiB blocks
        write_u32(&mut superblock, 24, 2)?; // log2(4096 / 1024)
        write_u32(&mut superblock, 28, 2)?;
        write_u32(&mut superblock, 32, BLOCKS_PER_GROUP)?;
        write_u32(&mut superblock, 36, BLOCKS_PER_GROUP)?;
        write_u32(&mut superblock, 40, INODES_PER_GROUP)?;
        write_u16(&mut superblock, 52, 0)?;
        write_u16(&mut superblock, 54, u16::MAX)?;
        write_u16(&mut superblock, 56, EXT2_MAGIC)?;
        write_u16(&mut superblock, 58, 1)?; // clean filesystem state
        write_u16(&mut superblock, 60, 1)?; // continue on errors
        write_u32(&mut superblock, 76, 1)?; // dynamic revision
        write_u32(&mut superblock, 84, 11)?;
        write_u16(&mut superblock, 88, INODE_SIZE as u16)?;
        write_u16(&mut superblock, 90, 0)?;
        write_u32(&mut superblock, 92, 0)?; // no compatible optional features
        write_u32(&mut superblock, 96, EXT2_FILETYPE_FEATURE)?;
        write_u32(&mut superblock, 100, 0x0001)?; // sparse_super only
        superblock[104..120].copy_from_slice(b"OCTAGRAM-EXT2-01");
        superblock[120..133].copy_from_slice(b"OCTAGRAM ROOT");

        // Write the primary and sparse backup superblocks. For 4 KiB EXT2,
        // the superblock occupies bytes 1024..2048 of the group's first block.
        for group in 0..groups_count {
            if !format_has_backup_superblock(group) {
                continue;
            }
            let group_start = group
                .checked_mul(BLOCKS_PER_GROUP)
                .ok_or(FsError::Unsupported)?;
            let mut block = vec![0u8; BLOCK_SIZE];
            let mut backup = superblock;
            write_u16(&mut backup, 90, group as u16)?;
            block[EXT2_SUPERBLOCK_OFFSET as usize
                ..EXT2_SUPERBLOCK_OFFSET as usize + EXT2_SUPERBLOCK_SIZE]
                .copy_from_slice(&backup);
            write_format_block(
                device,
                blocks_count,
                BLOCK_SIZE,
                group_start,
                &block,
                &mut progress,
            )?;
        }

        // Write primary and backup group descriptor tables.
        for group in 0..groups_count {
            if !format_has_backup_superblock(group) {
                continue;
            }
            let group_start = group
                .checked_mul(BLOCKS_PER_GROUP)
                .ok_or(FsError::Unsupported)?;
            for index in 0..gdt_blocks {
                let offset = index as usize * BLOCK_SIZE;
                let block_data = &group_descriptors[offset..offset + BLOCK_SIZE];
                write_format_block(
                    device,
                    blocks_count,
                    BLOCK_SIZE,
                    group_start + 1 + index,
                    block_data,
                    &mut progress,
                )?;
            }
        }

        // Create inode 2 (/) with a single directory block containing . and ...
        let mut root_inode = Inode::new(INODE_SIZE);
        root_inode.set_mode(0x4000 | 0o755);
        root_inode.set_links(2);
        root_inode.set_size(BLOCK_SIZE as u64, 0)?;
        root_inode.set_block_pointer(0, root_data_block)?;
        root_inode.set_sector_count(SECTORS_PER_BLOCK as u32);
        let inode_index = (EXT2_ROOT_INODE - 1) as usize;
        let byte_offset = inode_index * INODE_SIZE;
        let inode_block = root_inode_table + (byte_offset / BLOCK_SIZE) as u32;
        let inode_offset = byte_offset % BLOCK_SIZE;
        let mut inode_table_block = vec![0u8; BLOCK_SIZE];
        inode_table_block[inode_offset..inode_offset + INODE_SIZE]
            .copy_from_slice(&root_inode.bytes);
        write_format_block(
            device,
            blocks_count,
            BLOCK_SIZE,
            inode_block,
            &inode_table_block,
            &mut progress,
        )?;

        let mut root_directory = vec![0u8; BLOCK_SIZE];
        write_directory_record(
            &mut root_directory,
            0,
            12,
            EXT2_ROOT_INODE,
            ".",
            EXT2_FT_DIR,
            true,
        )?;
        write_directory_record(
            &mut root_directory,
            12,
            BLOCK_SIZE - 12,
            EXT2_ROOT_INODE,
            "..",
            EXT2_FT_DIR,
            true,
        )?;
        write_format_block(
            device,
            blocks_count,
            BLOCK_SIZE,
            root_data_block,
            &root_directory,
            &mut progress,
        )?;

        progress.finish()?;
        Ok(())
    }

    pub fn mount(device: BlockDeviceRef) -> Result<Self, FsError> {
        let (partition_start, partition_sectors, raw_superblock) =
            locate_superblock(device.as_ref())?;
        let superblock = parse_superblock(&raw_superblock)?;
        let sectors_per_block = (superblock.block_size / SECTOR_SIZE) as u64;
        let required_sectors = (superblock.blocks_count as u64)
            .checked_mul(sectors_per_block)
            .ok_or(FsError::InvalidData)?;
        if required_sectors > partition_sectors {
            return Err(FsError::InvalidData);
        }

        let block_size = superblock.block_size;
        let filesystem = Self {
            device,
            partition_start,
            partition_sectors,
            superblock,
            cache: Mutex::new(BlockCache::new(block_size)),
        };
        let root = filesystem.read_inode(EXT2_ROOT_INODE)?;
        if root.node_type()? != NodeType::Directory {
            return Err(FsError::InvalidData);
        }
        Ok(filesystem)
    }

    fn sectors_per_block(&self) -> u64 {
        (self.superblock.block_size / SECTOR_SIZE) as u64
    }

    /// LBA for `blocks` contiguous filesystem blocks, validated against the
    /// filesystem and partition bounds.
    fn block_lba(&self, block: u32, blocks: u32) -> Result<u64, FsError> {
        let end_block = block.checked_add(blocks).ok_or(FsError::IoError)?;
        if end_block > self.superblock.blocks_count {
            return Err(FsError::IoError);
        }
        let sectors = (blocks as u64)
            .checked_mul(self.sectors_per_block())
            .ok_or(FsError::IoError)?;
        let lba = self
            .partition_start
            .checked_add(
                (block as u64)
                    .checked_mul(self.sectors_per_block())
                    .ok_or(FsError::IoError)?,
            )
            .ok_or(FsError::IoError)?;
        let end = lba.checked_add(sectors).ok_or(FsError::IoError)?;
        let partition_end = self
            .partition_start
            .checked_add(self.partition_sectors)
            .ok_or(FsError::IoError)?;
        if end > partition_end {
            return Err(FsError::IoError);
        }
        Ok(lba)
    }

    fn read_block(&self, block: u32) -> Result<Vec<u8>, FsError> {
        let mut data = vec![0; self.superblock.block_size];
        self.read_block_into(block, &mut data)?;
        Ok(data)
    }

    /// Baca satu blok, dilayani dari cache bila mungkin.
    fn read_block_into(&self, block: u32, data: &mut [u8]) -> Result<(), FsError> {
        if data.len() != self.superblock.block_size {
            return Err(FsError::IoError);
        }
        let lba = self.block_lba(block, 1)?;
        if let Some(cached) = self.cache.lock().get(block) {
            data.copy_from_slice(cached);
            return Ok(());
        }
        self.device
            .read_sectors(lba, data)
            .map_err(|_| FsError::IoError)?;
        self.cache.lock().insert(block, data);
        Ok(())
    }

    /// Baca beberapa blok fisik yang berurutan dengan satu perintah disk.
    ///
    /// Sengaja melewati cache: data file dibaca sekali dan hanya akan
    /// mengusir metadata yang justru ingin dipertahankan di cache.
    fn read_block_run(&self, block: u32, data: &mut [u8]) -> Result<(), FsError> {
        let block_size = self.superblock.block_size;
        if data.is_empty() || !data.len().is_multiple_of(block_size) {
            return Err(FsError::IoError);
        }
        let lba = self.block_lba(block, (data.len() / block_size) as u32)?;
        self.device
            .read_sectors(lba, data)
            .map_err(|_| FsError::IoError)
    }

    fn write_block(&self, block: u32, data: &[u8]) -> Result<(), FsError> {
        if data.len() != self.superblock.block_size {
            return Err(FsError::IoError);
        }
        let lba = self.block_lba(block, 1)?;
        self.device
            .write_sectors(lba, data)
            .map_err(|_| FsError::IoError)?;
        self.cache.lock().insert(block, data);
        Ok(())
    }

    fn group_descriptor(&self, group: u32) -> Result<Vec<u8>, FsError> {
        if group >= self.superblock.groups_count {
            return Err(FsError::IoError);
        }
        let byte_offset = group as usize * EXT2_GROUP_DESC_SIZE;
        let block =
            self.superblock.group_desc_block + (byte_offset / self.superblock.block_size) as u32;
        let offset = byte_offset % self.superblock.block_size;
        let data = self.read_block(block)?;
        Ok(data[offset..offset + EXT2_GROUP_DESC_SIZE].to_vec())
    }

    /// Perbarui satu field group descriptor pada GDT primer.
    ///
    /// Salinan sparse tidak ikut ditulis: membaca descriptor selalu lewat GDT
    /// primer, dan menulis delapan salinan untuk setiap blok yang dialokasikan
    /// membuat penulisan file di guest berjalan jauh lebih lambat.
    fn update_group_descriptor(
        &self,
        group: u32,
        offset: usize,
        value: u16,
    ) -> Result<(), FsError> {
        let byte_offset = group as usize * EXT2_GROUP_DESC_SIZE + offset;
        let block_number = self
            .superblock
            .group_desc_block
            .checked_add((byte_offset / self.superblock.block_size) as u32)
            .ok_or(FsError::InvalidData)?;
        let offset_in_block = byte_offset % self.superblock.block_size;
        let mut data = self.read_block(block_number)?;
        data[offset_in_block..offset_in_block + 2].copy_from_slice(&value.to_le_bytes());
        self.write_block(block_number, &data)
    }

    /// Perbarui satu counter di superblock primer.
    ///
    /// Seperti ext2 di Linux, hanya superblock primer yang di-update saat
    /// runtime; salinan sparse diperbarui oleh `e2fsck -b` bila diperlukan.
    /// Menyalin setiap perubahan ke semua backup berarti belasan penulisan
    /// tambahan per blok yang dialokasikan. Counter nol pada backup (seperti
    /// yang ditinggalkan mke2fs) tidak lagi dapat memicu underflow karena tidak
    /// pernah dibaca.
    fn update_superblock_counter(&self, offset: usize, delta: i64) -> Result<(), FsError> {
        let offset_in_block =
            (EXT2_SUPERBLOCK_OFFSET % self.superblock.block_size as u64) as usize + offset;
        let block_number = self.superblock.first_data_block;
        let mut data = self.read_block(block_number)?;
        let old = read_u32(&data, offset_in_block)?;
        let updated = if delta < 0 {
            old.checked_sub(delta.unsigned_abs() as u32)
        } else {
            old.checked_add(delta as u32)
        }
        .ok_or(FsError::InvalidData)?;
        data[offset_in_block..offset_in_block + 4].copy_from_slice(&updated.to_le_bytes());
        self.write_block(block_number, &data)
    }

    fn has_backup_superblock(&self, group: u32) -> bool {
        if self.superblock.feature_ro_compat & 0x1 == 0 {
            return true;
        }
        group == 0 || group == 1 || [3, 5, 7].iter().any(|base| is_power_of(group, *base))
    }

    fn read_inode(&self, inode_number: u32) -> Result<Inode, FsError> {
        if inode_number == 0 || inode_number > self.superblock.inodes_count {
            return Err(FsError::NotFound);
        }
        let group = (inode_number - 1) / self.superblock.inodes_per_group;
        let index = (inode_number - 1) % self.superblock.inodes_per_group;
        let descriptor = self.group_descriptor(group)?;
        let table_block = read_u32(&descriptor, 8)?;
        let byte_offset = index as usize * self.superblock.inode_size;
        let block_number = table_block
            .checked_add((byte_offset / self.superblock.block_size) as u32)
            .ok_or(FsError::InvalidData)?;
        let offset = byte_offset % self.superblock.block_size;
        let data = self.read_block(block_number)?;
        Ok(Inode {
            bytes: data[offset..offset + self.superblock.inode_size].to_vec(),
        })
    }

    fn write_inode(&self, inode_number: u32, inode: &Inode) -> Result<(), FsError> {
        if inode_number == 0
            || inode_number > self.superblock.inodes_count
            || inode.bytes.len() != self.superblock.inode_size
        {
            return Err(FsError::InvalidData);
        }
        let group = (inode_number - 1) / self.superblock.inodes_per_group;
        let index = (inode_number - 1) % self.superblock.inodes_per_group;
        let descriptor = self.group_descriptor(group)?;
        let table_block = read_u32(&descriptor, 8)?;
        let byte_offset = index as usize * self.superblock.inode_size;
        let block_number = table_block
            .checked_add((byte_offset / self.superblock.block_size) as u32)
            .ok_or(FsError::InvalidData)?;
        let offset = byte_offset % self.superblock.block_size;
        let mut data = self.read_block(block_number)?;
        data[offset..offset + self.superblock.inode_size].copy_from_slice(&inode.bytes);
        self.write_block(block_number, &data)
    }

    fn block_at(&self, inode: &Inode, logical_block: usize) -> Result<Option<u32>, FsError> {
        if logical_block < EXT2_DIRECT_BLOCKS {
            let block = inode.block_pointer(logical_block)?;
            return self.validate_optional_block(block);
        }

        let entries = self.superblock.block_size / 4;
        let mut index = logical_block - EXT2_DIRECT_BLOCKS;
        if index < entries {
            return self.indirect_block(inode.block_pointer(12)?, 1, &[index]);
        }
        index -= entries;
        let double_count = entries.checked_mul(entries).ok_or(FsError::NoSpace)?;
        if index < double_count {
            return self.indirect_block(
                inode.block_pointer(13)?,
                2,
                &[index / entries, index % entries],
            );
        }
        index -= double_count;
        let triple_count = double_count.checked_mul(entries).ok_or(FsError::NoSpace)?;
        if index >= triple_count {
            return Err(FsError::NoSpace);
        }
        self.indirect_block(
            inode.block_pointer(14)?,
            3,
            &[
                index / double_count,
                (index / entries) % entries,
                index % entries,
            ],
        )
    }

    fn indirect_block(
        &self,
        mut block: u32,
        levels: usize,
        indices: &[usize],
    ) -> Result<Option<u32>, FsError> {
        if block == 0 {
            return Ok(None);
        }
        self.validate_data_block(block)?;
        for index in indices.iter().take(levels) {
            let data = self.read_block(block)?;
            block = read_u32(&data, index * 4)?;
            if block == 0 {
                return Ok(None);
            }
            self.validate_data_block(block)?;
        }
        Ok(Some(block))
    }

    fn validate_optional_block(&self, block: u32) -> Result<Option<u32>, FsError> {
        if block == 0 {
            Ok(None)
        } else if block < self.superblock.blocks_count {
            self.validate_data_block(block)?;
            Ok(Some(block))
        } else {
            Err(FsError::IoError)
        }
    }

    fn validate_data_block(&self, block: u32) -> Result<(), FsError> {
        if block < self.superblock.first_data_block || block >= self.superblock.blocks_count {
            return Err(FsError::InvalidData);
        }
        let relative = block - self.superblock.first_data_block;
        let group = relative / self.superblock.blocks_per_group;
        let bit = (relative % self.superblock.blocks_per_group) as usize;
        if self.is_metadata_block(block, group)? {
            return Err(FsError::InvalidData);
        }
        let descriptor = self.group_descriptor(group)?;
        let bitmap_block = read_u32(&descriptor, 0)?;
        let bitmap = self.read_block(bitmap_block)?;
        if bitmap[bit / 8] & (1 << (bit % 8)) == 0 {
            return Err(FsError::InvalidData);
        }
        Ok(())
    }

    fn is_metadata_block(&self, block: u32, group: u32) -> Result<bool, FsError> {
        let group_start =
            self.superblock.first_data_block + group * self.superblock.blocks_per_group;
        if self.has_backup_superblock(group) {
            let descriptor_blocks = (self.superblock.groups_count as usize * EXT2_GROUP_DESC_SIZE)
                .div_ceil(self.superblock.block_size) as u32;
            let reserved_gdt = if self.superblock.feature_compat & 0x10 != 0 {
                self.superblock.reserved_gdt_blocks as u32
            } else {
                0
            };
            let metadata_end = group_start
                .checked_add(1 + descriptor_blocks + reserved_gdt)
                .ok_or(FsError::InvalidData)?;
            if (group_start..metadata_end).contains(&block) {
                return Ok(true);
            }
        }

        let descriptor = self.group_descriptor(group)?;
        let block_bitmap = read_u32(&descriptor, 0)?;
        let inode_bitmap = read_u32(&descriptor, 4)?;
        let inode_table = read_u32(&descriptor, 8)?;
        let inode_table_blocks = (self.superblock.inodes_per_group as usize
            * self.superblock.inode_size)
            .div_ceil(self.superblock.block_size) as u32;
        Ok(block == block_bitmap
            || block == inode_bitmap
            || (inode_table..inode_table.saturating_add(inode_table_blocks)).contains(&block))
    }

    fn ensure_data_block(
        &mut self,
        inode: &mut Inode,
        logical_block: usize,
    ) -> Result<u32, FsError> {
        if logical_block < EXT2_DIRECT_BLOCKS {
            let current = inode.block_pointer(logical_block)?;
            if current != 0 {
                return self
                    .validate_optional_block(current)?
                    .ok_or(FsError::IoError);
            }
            let block = self.allocate_block()?;
            inode.set_block_pointer(logical_block, block)?;
            inode.add_sector_count(self.sectors_per_block() as u32)?;
            return Ok(block);
        }

        let entries = self.superblock.block_size / 4;
        let mut index = logical_block - EXT2_DIRECT_BLOCKS;
        let (root_slot, indices): (usize, Vec<usize>) = if index < entries {
            (12, vec![index])
        } else {
            index -= entries;
            let double_count = entries.checked_mul(entries).ok_or(FsError::NoSpace)?;
            if index < double_count {
                (13, vec![index / entries, index % entries])
            } else {
                index -= double_count;
                let triple_count = double_count.checked_mul(entries).ok_or(FsError::NoSpace)?;
                if index >= triple_count {
                    return Err(FsError::NoSpace);
                }
                (
                    14,
                    vec![
                        index / double_count,
                        (index / entries) % entries,
                        index % entries,
                    ],
                )
            }
        };

        let mut block = inode.block_pointer(root_slot)?;
        if block == 0 {
            block = self.allocate_block()?;
            inode.set_block_pointer(root_slot, block)?;
            inode.add_sector_count(self.sectors_per_block() as u32)?;
        }

        for (depth, index) in indices.iter().enumerate() {
            self.validate_data_block(block)?;
            let mut indirect = self.read_block(block)?;
            let mut child = read_u32(&indirect, index * 4)?;
            if child != 0 {
                self.validate_data_block(child)?;
            }
            if child == 0 {
                child = self.allocate_block()?;
                inode.add_sector_count(self.sectors_per_block() as u32)?;
                indirect[index * 4..index * 4 + 4].copy_from_slice(&child.to_le_bytes());
                self.write_block(block, &indirect)?;
            }
            if depth + 1 == indices.len() {
                return Ok(child);
            }
            block = child;
        }
        Err(FsError::IoError)
    }

    fn allocate_block(&self) -> Result<u32, FsError> {
        for group in 0..self.superblock.groups_count {
            let descriptor = self.group_descriptor(group)?;
            let free_count = read_u16(&descriptor, 12)?;
            if free_count == 0 {
                continue;
            }
            let bitmap_block = read_u32(&descriptor, 0)?;
            let mut bitmap = self.read_block(bitmap_block)?;
            let first_block =
                self.superblock.first_data_block + group * self.superblock.blocks_per_group;
            let valid_blocks = self
                .superblock
                .blocks_count
                .saturating_sub(first_block)
                .min(self.superblock.blocks_per_group) as usize;
            for bit in 0..valid_blocks {
                let byte_index = bit / 8;
                let bit_mask = 1 << (bit % 8);
                if bitmap[byte_index] & bit_mask != 0 {
                    continue;
                }
                let block_number = first_block + bit as u32;
                if block_number < self.superblock.first_data_block {
                    continue;
                }
                bitmap[byte_index] |= bit_mask;
                self.write_block(bitmap_block, &bitmap)?;
                self.update_group_descriptor(group, 12, free_count - 1)?;
                self.update_superblock_counter(12, -1)?;
                let zeroes = vec![0; self.superblock.block_size];
                if let Err(error) = self.write_block(block_number, &zeroes) {
                    self.free_block(block_number)?;
                    return Err(error);
                }
                return Ok(block_number);
            }
        }
        Err(FsError::NoSpace)
    }

    fn free_block(&self, block_number: u32) -> Result<(), FsError> {
        self.validate_data_block(block_number)?;
        let relative = block_number - self.superblock.first_data_block;
        let group = relative / self.superblock.blocks_per_group;
        let bit = (relative % self.superblock.blocks_per_group) as usize;
        let descriptor = self.group_descriptor(group)?;
        let bitmap_block = read_u32(&descriptor, 0)?;
        let mut bitmap = self.read_block(bitmap_block)?;
        let byte_index = bit / 8;
        let mask = 1 << (bit % 8);
        if bitmap[byte_index] & mask == 0 {
            return Err(FsError::InvalidData);
        }
        bitmap[byte_index] &= !mask;
        self.write_block(bitmap_block, &bitmap)?;
        let free_count = read_u16(&descriptor, 12)?
            .checked_add(1)
            .ok_or(FsError::InvalidData)?;
        self.update_group_descriptor(group, 12, free_count)?;
        self.update_superblock_counter(12, 1)
    }

    fn allocate_inode(&self, is_directory: bool) -> Result<u32, FsError> {
        for group in 0..self.superblock.groups_count {
            let descriptor = self.group_descriptor(group)?;
            let free_count = read_u16(&descriptor, 14)?;
            if free_count == 0 {
                continue;
            }
            let bitmap_block = read_u32(&descriptor, 4)?;
            let mut bitmap = self.read_block(bitmap_block)?;
            let first_inode = group * self.superblock.inodes_per_group + 1;
            let valid_inodes = self
                .superblock
                .inodes_count
                .saturating_sub(first_inode - 1)
                .min(self.superblock.inodes_per_group) as usize;
            for bit in 0..valid_inodes {
                let inode_number = first_inode + bit as u32;
                if inode_number < self.superblock.first_inode {
                    continue;
                }
                let byte_index = bit / 8;
                let mask = 1 << (bit % 8);
                if bitmap[byte_index] & mask != 0 {
                    continue;
                }
                bitmap[byte_index] |= mask;
                self.write_block(bitmap_block, &bitmap)?;
                self.update_group_descriptor(group, 14, free_count - 1)?;
                self.update_superblock_counter(16, -1)?;
                if is_directory {
                    let used_dirs = read_u16(&descriptor, 16)?
                        .checked_add(1)
                        .ok_or(FsError::NoSpace)?;
                    self.update_group_descriptor(group, 16, used_dirs)?;
                }
                return Ok(inode_number);
            }
        }
        Err(FsError::NoSpace)
    }

    fn free_inode(&self, inode_number: u32, was_directory: bool) -> Result<(), FsError> {
        if inode_number < self.superblock.first_inode || inode_number > self.superblock.inodes_count
        {
            return Err(FsError::InvalidData);
        }
        let group = (inode_number - 1) / self.superblock.inodes_per_group;
        let bit = ((inode_number - 1) % self.superblock.inodes_per_group) as usize;
        let descriptor = self.group_descriptor(group)?;
        let bitmap_block = read_u32(&descriptor, 4)?;
        let mut bitmap = self.read_block(bitmap_block)?;
        let byte_index = bit / 8;
        let mask = 1 << (bit % 8);
        if bitmap[byte_index] & mask == 0 {
            return Err(FsError::InvalidData);
        }
        bitmap[byte_index] &= !mask;
        self.write_block(bitmap_block, &bitmap)?;
        let free_count = read_u16(&descriptor, 14)?
            .checked_add(1)
            .ok_or(FsError::InvalidData)?;
        self.update_group_descriptor(group, 14, free_count)?;
        self.update_superblock_counter(16, 1)?;
        if was_directory {
            let used_dirs = read_u16(&descriptor, 16)?
                .checked_sub(1)
                .ok_or(FsError::InvalidData)?;
            self.update_group_descriptor(group, 16, used_dirs)?;
        }
        Ok(())
    }

    fn adjust_inode_sectors(&self, inode: &mut Inode, delta: i64) -> Result<(), FsError> {
        let current = inode.sector_count();
        let updated = if delta < 0 {
            current.checked_sub(delta.unsigned_abs() as u32)
        } else {
            current.checked_add(delta as u32)
        }
        .ok_or(FsError::InvalidData)?;
        inode.set_sector_count(updated);
        Ok(())
    }

    /// Berapa blok logis berurutan yang juga berurutan secara fisik, mulai
    /// dari `first_block`. Mulai dari 1 supaya blok pertama selalu ikut.
    fn contiguous_block_run(
        &self,
        inode: &Inode,
        logical_block: usize,
        first_block: u32,
        max_blocks: usize,
    ) -> Result<usize, FsError> {
        let mut run = 1;
        while run < max_blocks {
            let expected = match first_block.checked_add(run as u32) {
                Some(block) => block,
                None => break,
            };
            match self.block_at(inode, logical_block + run)? {
                Some(block) if block == expected => run += 1,
                _ => break,
            }
        }
        Ok(run)
    }

    fn read_file_range(
        &self,
        inode: &Inode,
        offset: usize,
        buffer: &mut [u8],
    ) -> Result<usize, FsError> {
        let size = usize::try_from(inode.size(self.superblock.feature_ro_compat)?)
            .map_err(|_| FsError::InvalidData)?;
        if offset >= size || buffer.is_empty() {
            return Ok(0);
        }
        let block_size = self.superblock.block_size;
        let count = buffer.len().min(size - offset);
        // Buffer bersama untuk satu run blok, supaya satu pembacaan 128 KiB
        // hanya menjadi satu perintah disk, bukan 32 perintah 4 KiB.
        let mut scratch: Vec<u8> = Vec::new();
        let mut copied = 0;
        while copied < count {
            let position = offset.checked_add(copied).ok_or(FsError::InvalidData)?;
            let logical_block = position / block_size;
            let block_offset = position % block_size;
            match self.block_at(inode, logical_block)? {
                Some(first_block) => {
                    let wanted = ((count - copied) + block_offset)
                        .div_ceil(block_size)
                        .min(READ_RUN_BLOCKS);
                    let run =
                        self.contiguous_block_run(inode, logical_block, first_block, wanted)?;
                    let bytes = run * block_size;
                    scratch.resize(bytes, 0);
                    if run == 1 {
                        self.read_block_into(first_block, &mut scratch[..bytes])?;
                    } else {
                        self.read_block_run(first_block, &mut scratch[..bytes])?;
                    }
                    let available = bytes - block_offset;
                    let take = available.min(count - copied);
                    buffer[copied..copied + take]
                        .copy_from_slice(&scratch[block_offset..block_offset + take]);
                    copied += take;
                }
                None => {
                    let take = (block_size - block_offset).min(count - copied);
                    buffer[copied..copied + take].fill(0);
                    copied += take;
                }
            }
        }
        Ok(copied)
    }

    fn write_file_range(
        &mut self,
        inode: &mut Inode,
        offset: usize,
        bytes: &[u8],
    ) -> Result<(), FsError> {
        let mut written = 0;
        while written < bytes.len() {
            let position = offset.checked_add(written).ok_or(FsError::NoSpace)?;
            let logical_block = position / self.superblock.block_size;
            let block_offset = position % self.superblock.block_size;
            let count = (self.superblock.block_size - block_offset).min(bytes.len() - written);
            let block = self.ensure_data_block(inode, logical_block)?;
            let mut data = self.read_block(block)?;
            data[block_offset..block_offset + count]
                .copy_from_slice(&bytes[written..written + count]);
            self.write_block(block, &data)?;
            written += count;
        }
        Ok(())
    }

    fn directory_records(&self, inode: &Inode) -> Result<Vec<DirectoryRecord>, FsError> {
        if inode.node_type()? != NodeType::Directory {
            return Err(FsError::NotDirectory);
        }
        let size = usize::try_from(inode.size(self.superblock.feature_ro_compat)?)
            .map_err(|_| FsError::InvalidData)?;
        let block_count = size.div_ceil(self.superblock.block_size);
        if block_count > self.superblock.blocks_count as usize {
            return Err(FsError::InvalidData);
        }
        let mut records = Vec::new();
        for block_index in 0..block_count {
            let Some(block_number) = self.block_at(inode, block_index)? else {
                continue;
            };
            let data = self.read_block(block_number)?;
            let mut offset = 0;
            while offset < self.superblock.block_size {
                if offset + 8 > data.len() {
                    return Err(FsError::InvalidData);
                }
                let inode_number = read_u32(&data, offset)?;
                let record_length = read_u16(&data, offset + 4)? as usize;
                let name_length = if self.superblock.feature_incompat & EXT2_FILETYPE_FEATURE != 0 {
                    data[offset + 6] as usize
                } else {
                    read_u16(&data, offset + 6)? as usize
                };
                let file_type = if self.superblock.feature_incompat & EXT2_FILETYPE_FEATURE != 0 {
                    data[offset + 7]
                } else {
                    0
                };
                if record_length < 8
                    || record_length % 4 != 0
                    || offset + record_length > data.len()
                    || name_length > record_length - 8
                {
                    return Err(FsError::InvalidData);
                }
                if inode_number != 0 && name_length != 0 {
                    let name_bytes = &data[offset + 8..offset + 8 + name_length];
                    if name_bytes.contains(&0) || name_bytes.contains(&b'/') {
                        return Err(FsError::InvalidData);
                    }
                    let name = encode_path_bytes(name_bytes)?;
                    records.push(DirectoryRecord {
                        inode: inode_number,
                        name,
                        file_type,
                        block_index,
                        offset,
                        record_length,
                    });
                }
                offset += record_length;
            }
        }
        Ok(records)
    }

    fn lookup_inode(&self, path: &str) -> Result<(u32, Inode), FsError> {
        let path = normalize_path(path)?;
        let mut inode_number = EXT2_ROOT_INODE;
        let mut inode = self.read_inode(inode_number)?;
        for component in path.split('/').filter(|part| !part.is_empty()) {
            if inode.node_type()? != NodeType::Directory {
                return Err(FsError::NotDirectory);
            }
            let record = self
                .directory_records(&inode)?
                .into_iter()
                .find(|record| record.name == component)
                .ok_or(FsError::NotFound)?;
            inode_number = record.inode;
            inode = self.read_inode(inode_number)?;
        }
        Ok((inode_number, inode))
    }

    fn parent_and_name(&self, path: &str) -> Result<(u32, Inode, String), FsError> {
        let path = normalize_path(path)?;
        if path == "/" {
            return Err(FsError::InvalidPath);
        }
        let split = path.rfind('/').ok_or(FsError::InvalidPath)?;
        let parent_path = if split == 0 { "/" } else { &path[..split] };
        let name = &path[split + 1..];
        validate_name(name)?;
        let (parent_number, parent_inode) = self.lookup_inode(parent_path)?;
        if parent_inode.node_type()? != NodeType::Directory {
            return Err(FsError::NotDirectory);
        }
        Ok((parent_number, parent_inode, name.to_string()))
    }

    fn insert_directory_entry(
        &mut self,
        parent_number: u32,
        name: &str,
        child_number: u32,
        file_type: u8,
    ) -> Result<(), FsError> {
        validate_name(name)?;
        let name_bytes = decode_path_bytes(name)?;
        let mut parent = self.read_inode(parent_number)?;
        if parent.node_type()? != NodeType::Directory {
            return Err(FsError::NotDirectory);
        }
        if self
            .directory_records(&parent)?
            .iter()
            .any(|record| record.name == name)
        {
            return Err(FsError::AlreadyExists);
        }

        if parent.flags() & EXT2_INDEX_FL != 0 {
            parent.set_flags(parent.flags() & !EXT2_INDEX_FL);
            self.write_inode(parent_number, &parent)?;
        }

        let needed = directory_record_size(name_bytes.len());
        let block_count = usize::try_from(parent.size(self.superblock.feature_ro_compat)?)
            .map_err(|_| FsError::InvalidData)?
            .div_ceil(self.superblock.block_size);
        for block_index in 0..block_count {
            let Some(block_number) = self.block_at(&parent, block_index)? else {
                continue;
            };
            let mut data = self.read_block(block_number)?;
            let mut offset = 0;
            while offset < self.superblock.block_size {
                let current_inode = read_u32(&data, offset)?;
                let record_length = read_u16(&data, offset + 4)? as usize;
                let name_length = if self.superblock.feature_incompat & EXT2_FILETYPE_FEATURE != 0 {
                    data[offset + 6] as usize
                } else {
                    read_u16(&data, offset + 6)? as usize
                };
                if record_length < 8
                    || record_length % 4 != 0
                    || offset + record_length > self.superblock.block_size
                    || name_length > record_length - 8
                {
                    return Err(FsError::InvalidData);
                }
                if current_inode == 0 && record_length >= needed {
                    let used_length = if record_length - needed >= 8 {
                        needed
                    } else {
                        record_length
                    };
                    write_directory_record(
                        &mut data,
                        offset,
                        used_length,
                        child_number,
                        name,
                        file_type,
                        self.superblock.feature_incompat & EXT2_FILETYPE_FEATURE != 0,
                    )?;
                    if used_length < record_length {
                        write_free_directory_record(
                            &mut data,
                            offset + used_length,
                            record_length - used_length,
                        )?;
                    }
                    return self.write_block(block_number, &data);
                }
                if current_inode != 0 {
                    let used_length = directory_record_size(name_length);
                    if record_length >= used_length + needed {
                        write_u16(&mut data, offset + 4, used_length as u16)?;
                        write_directory_record(
                            &mut data,
                            offset + used_length,
                            record_length - used_length,
                            child_number,
                            name,
                            file_type,
                            self.superblock.feature_incompat & EXT2_FILETYPE_FEATURE != 0,
                        )?;
                        return self.write_block(block_number, &data);
                    }
                }
                offset += record_length;
            }
        }

        let size = usize::try_from(parent.size(self.superblock.feature_ro_compat)?)
            .map_err(|_| FsError::InvalidData)?;
        if size % self.superblock.block_size != 0 {
            return Err(FsError::InvalidData);
        }
        let new_block_index = size / self.superblock.block_size;
        let block_number = self.ensure_data_block(&mut parent, new_block_index)?;
        let mut data = vec![0; self.superblock.block_size];
        write_directory_record(
            &mut data,
            0,
            self.superblock.block_size,
            child_number,
            name,
            file_type,
            self.superblock.feature_incompat & EXT2_FILETYPE_FEATURE != 0,
        )?;
        self.write_block(block_number, &data)?;
        parent.set_size(
            (size + self.superblock.block_size) as u64,
            self.superblock.feature_ro_compat,
        )?;
        self.write_inode(parent_number, &parent)
    }

    /// Best-effort undo of a partially applied rename so a failure cannot make
    /// the same inode reachable from two names.
    fn rollback_rename_entry(&self, parent_number: u32, name: &str) -> Result<(), FsError> {
        let parent = self.read_inode(parent_number)?;
        self.remove_directory_entry(&parent, name)?;
        Ok(())
    }

    fn remove_directory_entry(&self, parent: &Inode, name: &str) -> Result<u32, FsError> {
        for record in self.directory_records(parent)? {
            if record.name != name {
                continue;
            }
            let block_number = self
                .block_at(parent, record.block_index)?
                .ok_or(FsError::InvalidData)?;
            let mut data = self.read_block(block_number)?;
            if record.offset != 0 {
                let mut previous_offset = 0;
                let mut offset = 0;
                while offset < record.offset {
                    previous_offset = offset;
                    offset += read_u16(&data, offset + 4)? as usize;
                }
                if offset != record.offset {
                    return Err(FsError::InvalidData);
                }
                let previous_length = read_u16(&data, previous_offset + 4)? as usize;
                let merged = previous_length
                    .checked_add(record.record_length)
                    .ok_or(FsError::InvalidData)?;
                write_u16(&mut data, previous_offset + 4, merged as u16)?;
            } else {
                write_u32(&mut data, record.offset, 0)?;
                data[record.offset + 6] = 0;
                data[record.offset + 7] = 0;
            }
            self.write_block(block_number, &data)?;
            return Ok(record.inode);
        }
        Err(FsError::NotFound)
    }

    fn write_zero_range(
        &mut self,
        inode: &mut Inode,
        mut offset: usize,
        mut length: usize,
    ) -> Result<(), FsError> {
        let zeroes = [0u8; 4096];
        while length > 0 {
            let count = length.min(zeroes.len());
            self.write_file_range(inode, offset, &zeroes[..count])?;
            offset = offset.checked_add(count).ok_or(FsError::NoSpace)?;
            length -= count;
        }
        Ok(())
    }

    fn clear_data_block(&mut self, inode: &mut Inode, logical_block: usize) -> Result<(), FsError> {
        if logical_block < EXT2_DIRECT_BLOCKS {
            let block = inode.block_pointer(logical_block)?;
            if block != 0 {
                inode.set_block_pointer(logical_block, 0)?;
                self.free_block(block)?;
                self.adjust_inode_sectors(inode, -(self.sectors_per_block() as i64))?;
            }
            return Ok(());
        }

        let entries = self.superblock.block_size / 4;
        let mut index = logical_block - EXT2_DIRECT_BLOCKS;
        let (root_slot, indices): (usize, Vec<usize>) = if index < entries {
            (12, vec![index])
        } else {
            index -= entries;
            let double_count = entries.checked_mul(entries).ok_or(FsError::NoSpace)?;
            if index < double_count {
                (13, vec![index / entries, index % entries])
            } else {
                index -= double_count;
                let triple_count = double_count.checked_mul(entries).ok_or(FsError::NoSpace)?;
                if index >= triple_count {
                    return Err(FsError::NoSpace);
                }
                (
                    14,
                    vec![
                        index / double_count,
                        (index / entries) % entries,
                        index % entries,
                    ],
                )
            }
        };
        let root = inode.block_pointer(root_slot)?;
        if root == 0 {
            return Ok(());
        }
        self.validate_data_block(root)?;
        if self.clear_indirect_block(inode, root, indices.len(), &indices)? {
            self.adjust_inode_sectors(inode, -(self.sectors_per_block() as i64))?;
            self.free_block(root)?;
            inode.set_block_pointer(root_slot, 0)?;
        }
        Ok(())
    }

    fn clear_indirect_block(
        &mut self,
        inode: &mut Inode,
        block: u32,
        levels: usize,
        indices: &[usize],
    ) -> Result<bool, FsError> {
        self.validate_data_block(block)?;
        let mut data = self.read_block(block)?;
        let index = indices[0];
        let child = read_u32(&data, index * 4)?;
        if child != 0 {
            self.validate_data_block(child)?;
            if levels == 1 {
                self.free_block(child)?;
                self.adjust_inode_sectors(inode, -(self.sectors_per_block() as i64))?;
                write_u32(&mut data, index * 4, 0)?;
            } else if self.clear_indirect_block(inode, child, levels - 1, &indices[1..])? {
                self.adjust_inode_sectors(inode, -(self.sectors_per_block() as i64))?;
                write_u32(&mut data, index * 4, 0)?;
                self.free_block(child)?;
            }
            self.write_block(block, &data)?;
        }
        let empty = data
            .chunks_exact(4)
            .all(|entry| entry.iter().all(|byte| *byte == 0));
        Ok(empty)
    }

    fn free_inode_storage(&self, inode: &Inode) -> Result<(), FsError> {
        let xattr_block = read_u32(&inode.bytes, 104)?;
        if xattr_block != 0 {
            self.validate_data_block(xattr_block)?;
            let mut xattr = self.read_block(xattr_block)?;
            if read_u32(&xattr, 0)? != 0xEA02_0000 {
                return Err(FsError::InvalidData);
            }
            let references = read_u32(&xattr, 4)?;
            if references == 0 {
                return Err(FsError::InvalidData);
            }
            if references == 1 {
                self.free_block(xattr_block)?;
            } else {
                write_u32(&mut xattr, 4, references - 1)?;
                self.write_block(xattr_block, &xattr)?;
            }
        }
        if inode.node_type()? == NodeType::Symlink
            && inode.size(self.superblock.feature_ro_compat)? <= 60
            && inode.sector_count() == 0
        {
            return Ok(());
        }
        for index in 0..EXT2_DIRECT_BLOCKS {
            let block = inode.block_pointer(index)?;
            if block != 0 {
                self.free_block(block)?;
            }
        }
        for (index, levels) in [(12, 1), (13, 2), (14, 3)] {
            let block = inode.block_pointer(index)?;
            if block != 0 {
                self.free_indirect_tree(block, levels)?;
            }
        }
        Ok(())
    }

    fn free_indirect_tree(&self, block: u32, levels: usize) -> Result<(), FsError> {
        self.validate_data_block(block)?;
        let data = self.read_block(block)?;
        for index in 0..self.superblock.block_size / 4 {
            let child = read_u32(&data, index * 4)?;
            if child != 0 {
                self.validate_data_block(child)?;
                if levels == 1 {
                    self.free_block(child)?;
                } else {
                    self.free_indirect_tree(child, levels - 1)?;
                }
            }
        }
        self.free_block(block)
    }

    fn directory_is_empty(&self, inode: &Inode) -> Result<bool, FsError> {
        Ok(self
            .directory_records(inode)?
            .iter()
            .all(|record| record.name == "." || record.name == ".."))
    }
}

impl FileSystem for Ext2 {
    fn name(&self) -> &'static str {
        "ext2"
    }
    fn metadata(&self, path: &str) -> Result<Metadata, FsError> {
        let (_, inode) = self.lookup_inode(path)?;
        Ok(Metadata {
            node_type: inode.node_type()?,
            len: usize::try_from(inode.size(self.superblock.feature_ro_compat)?)
                .map_err(|_| FsError::InvalidData)?,
            permissions: inode.mode() & 0o777,
            modified: Some(u64::from(inode.modified_time())),
        })
    }

    fn read_link(&self, path: &str) -> Result<String, FsError> {
        let (_, inode) = self.lookup_inode(path)?;
        if inode.node_type()? != NodeType::Symlink {
            return Err(FsError::Unsupported);
        }
        let size = usize::try_from(inode.size(self.superblock.feature_ro_compat)?)
            .map_err(|_| FsError::InvalidData)?;
        let mut bytes = vec![0; size];
        if size <= 60 && inode.sector_count() == 0 {
            bytes.copy_from_slice(
                inode
                    .bytes
                    .get(EXT2_INODE_POINTERS_OFFSET..EXT2_INODE_POINTERS_OFFSET + size)
                    .ok_or(FsError::InvalidData)?,
            );
        } else {
            let count = self.read_file_range(&inode, 0, &mut bytes)?;
            if count != size {
                return Err(FsError::IoError);
            }
        }
        encode_path_bytes(&bytes)
    }

    fn read(&self, path: &str, offset: usize, buffer: &mut [u8]) -> Result<usize, FsError> {
        let (_, inode) = self.lookup_inode(path)?;
        match inode.node_type()? {
            NodeType::Directory => Err(FsError::IsDirectory),
            NodeType::File => self.read_file_range(&inode, offset, buffer),
            NodeType::Symlink => Err(FsError::Unsupported),
        }
    }

    fn write(&mut self, path: &str, offset: usize, data: &[u8]) -> Result<usize, FsError> {
        let (inode_number, mut inode) = self.lookup_inode(path)?;
        if inode.node_type()? != NodeType::File {
            return Err(if inode.node_type()? == NodeType::Directory {
                FsError::IsDirectory
            } else {
                FsError::Unsupported
            });
        }
        if data.is_empty() {
            return Ok(0);
        }
        let old_size = usize::try_from(inode.size(self.superblock.feature_ro_compat)?)
            .map_err(|_| FsError::NoSpace)?;
        let end = offset.checked_add(data.len()).ok_or(FsError::NoSpace)?;
        if offset > old_size {
            self.write_zero_range(&mut inode, old_size, offset - old_size)?;
        }
        self.write_file_range(&mut inode, offset, data)?;
        inode.set_modified_time(current_timestamp().unwrap_or(0))?;
        if end > old_size {
            inode.set_size(end as u64, self.superblock.feature_ro_compat)?;
        }
        self.write_inode(inode_number, &inode)?;
        Ok(data.len())
    }

    fn truncate(&mut self, path: &str, length: usize) -> Result<(), FsError> {
        let (inode_number, mut inode) = self.lookup_inode(path)?;
        if inode.node_type()? != NodeType::File {
            return Err(if inode.node_type()? == NodeType::Directory {
                FsError::IsDirectory
            } else {
                FsError::Unsupported
            });
        }
        let old_size = usize::try_from(inode.size(self.superblock.feature_ro_compat)?)
            .map_err(|_| FsError::NoSpace)?;
        if length > old_size {
            self.write_zero_range(&mut inode, old_size, length - old_size)?;
        } else if length < old_size {
            let first_free_block = length.div_ceil(self.superblock.block_size);
            let old_block_count = old_size.div_ceil(self.superblock.block_size);
            for block_index in first_free_block..old_block_count {
                self.clear_data_block(&mut inode, block_index)?;
            }
            if length % self.superblock.block_size != 0 {
                let block_index = length / self.superblock.block_size;
                if let Some(block) = self.block_at(&inode, block_index)? {
                    let mut data = self.read_block(block)?;
                    data[length % self.superblock.block_size..].fill(0);
                    self.write_block(block, &data)?;
                }
            }
        }
        inode.set_size(length as u64, self.superblock.feature_ro_compat)?;
        inode.set_modified_time(current_timestamp().unwrap_or(0))?;
        self.write_inode(inode_number, &inode)
    }

    fn set_permissions(&mut self, path: &str, permissions: u16) -> Result<(), FsError> {
        if permissions & !0o777 != 0 {
            return Err(FsError::InvalidData);
        }
        let (inode_number, mut inode) = self.lookup_inode(path)?;
        inode.set_mode((inode.mode() & !0o777) | permissions);
        self.write_inode(inode_number, &inode)
    }

    fn hard_link(&mut self, source: &str, target: &str) -> Result<(), FsError> {
        let source = normalize_path(source)?;
        let target = normalize_path(target)?;
        let (inode_number, mut inode) = self.lookup_inode(&source)?;
        if inode.node_type()? == NodeType::Directory {
            return Err(FsError::Unsupported);
        }
        let (parent_number, _, name) = self.parent_and_name(&target)?;
        if self
            .directory_records(&self.read_inode(parent_number)?)?
            .iter()
            .any(|record| record.name == name)
        {
            return Err(FsError::AlreadyExists);
        }

        let old_links = inode.links();
        let new_links = old_links.checked_add(1).ok_or(FsError::NoSpace)?;
        inode.set_links(new_links);
        inode.set_modified_time(current_timestamp().unwrap_or(0))?;
        self.write_inode(inode_number, &inode)?;
        let file_type = match inode.node_type()? {
            NodeType::File => EXT2_FT_REG_FILE,
            NodeType::Symlink => EXT2_FT_SYMLINK,
            NodeType::Directory => return Err(FsError::Unsupported),
        };
        if let Err(error) =
            self.insert_directory_entry(parent_number, &name, inode_number, file_type)
        {
            inode.set_links(old_links);
            inode.set_modified_time(current_timestamp().unwrap_or(0))?;
            self.write_inode(inode_number, &inode)?;
            return Err(error);
        }
        Ok(())
    }

    fn create_file(&mut self, path: &str) -> Result<(), FsError> {
        let (parent_number, _, name) = self.parent_and_name(path)?;
        let inode_number = self.allocate_inode(false)?;
        let mut inode = Inode::new(self.superblock.inode_size);
        inode.set_mode(0x8000 | 0o644);
        inode.set_links(1);
        inode.set_modified_time(current_timestamp().unwrap_or(0))?;
        if let Err(error) = self.write_inode(inode_number, &inode).and_then(|_| {
            self.insert_directory_entry(parent_number, &name, inode_number, EXT2_FT_REG_FILE)
        }) {
            self.free_inode(inode_number, false)?;
            return Err(error);
        }
        Ok(())
    }

    fn create_dir(&mut self, path: &str) -> Result<(), FsError> {
        let (parent_number, _, name) = self.parent_and_name(path)?;
        let inode_number = self.allocate_inode(true)?;
        let mut inode = Inode::new(self.superblock.inode_size);
        inode.set_mode(0x4000 | 0o755);
        inode.set_links(2);
        inode.set_modified_time(current_timestamp().unwrap_or(0))?;
        let data_block = match self.allocate_block() {
            Ok(block) => block,
            Err(error) => {
                self.free_inode(inode_number, true)?;
                return Err(error);
            }
        };
        inode.set_size(
            self.superblock.block_size as u64,
            self.superblock.feature_ro_compat,
        )?;
        inode.set_block_pointer(0, data_block)?;
        inode.set_sector_count(self.sectors_per_block() as u32);
        let mut directory_block = vec![0; self.superblock.block_size];
        let filetype = self.superblock.feature_incompat & EXT2_FILETYPE_FEATURE != 0;
        write_directory_record(
            &mut directory_block,
            0,
            12,
            inode_number,
            ".",
            EXT2_FT_DIR,
            filetype,
        )?;
        write_directory_record(
            &mut directory_block,
            12,
            self.superblock.block_size - 12,
            parent_number,
            "..",
            EXT2_FT_DIR,
            filetype,
        )?;
        let result = self
            .write_block(data_block, &directory_block)
            .and_then(|_| self.write_inode(inode_number, &inode))
            .and_then(|_| {
                self.insert_directory_entry(parent_number, &name, inode_number, EXT2_FT_DIR)
            });
        if let Err(error) = result {
            self.free_block(data_block)?;
            self.free_inode(inode_number, true)?;
            return Err(error);
        }
        let mut parent = self.read_inode(parent_number)?;
        parent.set_links(parent.links().checked_add(1).ok_or(FsError::NoSpace)?);
        parent.set_modified_time(current_timestamp().unwrap_or(0))?;
        self.write_inode(parent_number, &parent)
    }

    fn create_symlink(&mut self, target: &str, path: &str) -> Result<(), FsError> {
        let target_bytes = decode_path_bytes(target)?;
        if target_bytes.is_empty()
            || target_bytes.len() > u32::MAX as usize
            || target_bytes.contains(&0)
        {
            return Err(FsError::InvalidPath);
        }
        let (parent_number, _, name) = self.parent_and_name(path)?;
        let inode_number = self.allocate_inode(false)?;
        let mut inode = Inode::new(self.superblock.inode_size);
        inode.set_mode(0xA000 | 0o777);
        inode.set_links(1);
        inode.set_modified_time(current_timestamp().unwrap_or(0))?;
        inode.set_size(target_bytes.len() as u64, self.superblock.feature_ro_compat)?;
        let result = if target_bytes.len() <= 60 {
            inode.bytes
                [EXT2_INODE_POINTERS_OFFSET..EXT2_INODE_POINTERS_OFFSET + target_bytes.len()]
                .copy_from_slice(&target_bytes);
            self.write_inode(inode_number, &inode)
        } else {
            let result = self.write_file_range(&mut inode, 0, &target_bytes);
            if result.is_ok() {
                self.write_inode(inode_number, &inode)
            } else {
                result
            }
        }
        .and_then(|_| {
            self.insert_directory_entry(parent_number, &name, inode_number, EXT2_FT_SYMLINK)
        });
        if let Err(error) = result {
            self.free_inode_storage(&inode)?;
            self.free_inode(inode_number, false)?;
            return Err(error);
        }
        Ok(())
    }

    fn remove(&mut self, path: &str) -> Result<(), FsError> {
        let (parent_number, mut parent, name) = self.parent_and_name(path)?;
        if parent.flags() & EXT2_INDEX_FL != 0 {
            parent.set_flags(parent.flags() & !EXT2_INDEX_FL);
            self.write_inode(parent_number, &parent)?;
        }
        let target_number = self
            .directory_records(&parent)?
            .into_iter()
            .find(|record| record.name == name)
            .map(|record| record.inode)
            .ok_or(FsError::NotFound)?;
        let mut target = self.read_inode(target_number)?;
        let node_type = target.node_type()?;
        if node_type == NodeType::Directory && !self.directory_is_empty(&target)? {
            return Err(FsError::DirectoryNotEmpty);
        }
        self.remove_directory_entry(&parent, &name)?;

        if node_type == NodeType::Directory {
            let mut parent = self.read_inode(parent_number)?;
            parent.set_links(parent.links().checked_sub(1).ok_or(FsError::InvalidData)?);
            self.write_inode(parent_number, &parent)?;
            self.free_inode_storage(&target)?;
            target.clear();
            self.write_inode(target_number, &target)?;
            self.free_inode(target_number, true)
        } else if target.links() > 1 {
            target.set_links(target.links() - 1);
            self.write_inode(target_number, &target)
        } else {
            self.free_inode_storage(&target)?;
            target.clear();
            self.write_inode(target_number, &target)?;
            self.free_inode(target_number, false)
        }
    }

    fn rename(&mut self, source: &str, target: &str) -> Result<(), FsError> {
        let source = normalize_path(source)?;
        let target = normalize_path(target)?;
        if source == target {
            // A same-path rename is a no-op only if the source exists.
            // Resolve it first so rename("missing", "missing") reports ENOENT.
            self.lookup_inode(&source)?;
            return Ok(());
        }
        let (source_parent_number, _, source_name) = self.parent_and_name(&source)?;
        let (target_parent_number, _, target_name) = self.parent_and_name(&target)?;
        let (source_inode_number, source_inode) = self.lookup_inode(&source)?;
        let node_type = source_inode.node_type()?;
        // A directory moved to another parent would keep a stale `..` entry, so
        // refuse that move instead of corrupting the tree.
        if node_type == NodeType::Directory && source_parent_number != target_parent_number {
            return Err(FsError::Unsupported);
        }
        // Cargo publishes build artifacts by renaming a temporary file over
        // the previous output. Support that common POSIX case without
        // destroying the old inode until the new directory entry is installed.
        let replaced = match self.lookup_inode(&target) {
            Ok((inode_number, inode)) => {
                // POSIX rename is a no-op when both names already refer to
                // the same inode (for example, two hard links to one file).
                if inode_number == source_inode_number {
                    return Ok(());
                }
                if node_type != NodeType::File || inode.node_type()? != NodeType::File {
                    return Err(if inode.node_type()? == NodeType::Directory {
                        FsError::IsDirectory
                    } else {
                        FsError::Unsupported
                    });
                }
                Some((inode_number, inode))
            }
            Err(FsError::NotFound) => None,
            Err(error) => return Err(error),
        };
        let file_type = match node_type {
            NodeType::File => EXT2_FT_REG_FILE,
            NodeType::Directory => EXT2_FT_DIR,
            NodeType::Symlink => EXT2_FT_SYMLINK,
        };
        if replaced.is_some() {
            let target_parent = self.read_inode(target_parent_number)?;
            self.remove_directory_entry(&target_parent, &target_name)?;
        }
        if let Err(error) = self.insert_directory_entry(
            target_parent_number,
            &target_name,
            source_inode_number,
            file_type,
        ) {
            if let Some((replaced_number, replaced_inode)) = replaced.as_ref() {
                let restore_type = match replaced_inode.node_type()? {
                    NodeType::File => EXT2_FT_REG_FILE,
                    NodeType::Directory => EXT2_FT_DIR,
                    NodeType::Symlink => EXT2_FT_SYMLINK,
                };
                self.insert_directory_entry(
                    target_parent_number,
                    &target_name,
                    *replaced_number,
                    restore_type,
                )?;
            }
            return Err(error);
        }
        let source_parent = match self.read_inode(source_parent_number) {
            Ok(inode) => inode,
            Err(error) => {
                self.rollback_rename_entry(target_parent_number, &target_name)?;
                if let Some((replaced_number, replaced_inode)) = replaced.as_ref() {
                    let restore_type = match replaced_inode.node_type()? {
                        NodeType::File => EXT2_FT_REG_FILE,
                        NodeType::Directory => EXT2_FT_DIR,
                        NodeType::Symlink => EXT2_FT_SYMLINK,
                    };
                    self.insert_directory_entry(
                        target_parent_number,
                        &target_name,
                        *replaced_number,
                        restore_type,
                    )?;
                }
                return Err(error);
            }
        };
        if let Err(error) = self.remove_directory_entry(&source_parent, &source_name) {
            self.rollback_rename_entry(target_parent_number, &target_name)?;
            if let Some((replaced_number, replaced_inode)) = replaced.as_ref() {
                let restore_type = match replaced_inode.node_type()? {
                    NodeType::File => EXT2_FT_REG_FILE,
                    NodeType::Directory => EXT2_FT_DIR,
                    NodeType::Symlink => EXT2_FT_SYMLINK,
                };
                self.insert_directory_entry(
                    target_parent_number,
                    &target_name,
                    *replaced_number,
                    restore_type,
                )?;
            }
            return Err(error);
        }
        if let Some((replaced_number, mut replaced_inode)) = replaced {
            if replaced_inode.links() > 1 {
                replaced_inode.set_links(replaced_inode.links() - 1);
                self.write_inode(replaced_number, &replaced_inode)?;
            } else {
                self.free_inode_storage(&replaced_inode)?;
                replaced_inode.clear();
                self.write_inode(replaced_number, &replaced_inode)?;
                self.free_inode(replaced_number, false)?;
            }
        }
        let timestamp = current_timestamp().unwrap_or(0);
        for parent_number in [source_parent_number, target_parent_number] {
            let mut parent = self.read_inode(parent_number)?;
            parent.set_modified_time(timestamp)?;
            self.write_inode(parent_number, &parent)?;
        }
        Ok(())
    }

    fn read_dir(&self, path: &str) -> Result<Vec<DirectoryEntry>, FsError> {
        let (_, inode) = self.lookup_inode(path)?;
        let records = self.directory_records(&inode)?;
        let mut entries = Vec::new();
        for record in records {
            if record.name == "." || record.name == ".." {
                continue;
            }
            let child = self.read_inode(record.inode)?;
            let node_type = child.node_type()?;
            let len = if node_type == NodeType::Directory {
                0
            } else {
                usize::try_from(child.size(self.superblock.feature_ro_compat)?)
                    .map_err(|_| FsError::InvalidData)?
            };
            let _ = record.file_type;
            entries.push(DirectoryEntry {
                name: record.name,
                metadata: Metadata {
                    node_type,
                    len,
                    permissions: child.mode() & 0o777,
                    modified: Some(u64::from(child.modified_time())),
                },
            });
        }
        Ok(entries)
    }
}

impl Inode {
    fn new(size: usize) -> Self {
        Self {
            bytes: vec![0; size],
        }
    }

    fn clear(&mut self) {
        self.bytes.fill(0);
    }

    fn modified_time(&self) -> u32 {
        u32::from_le_bytes(self.bytes[16..20].try_into().unwrap())
    }

    fn set_modified_time(&mut self, seconds: u64) -> Result<(), FsError> {
        let seconds = u32::try_from(seconds).map_err(|_| FsError::NoSpace)?;
        self.bytes[16..20].copy_from_slice(&seconds.to_le_bytes());
        Ok(())
    }

    fn mode(&self) -> u16 {
        u16::from_le_bytes([self.bytes[0], self.bytes[1]])
    }

    fn set_mode(&mut self, mode: u16) {
        self.bytes[0..2].copy_from_slice(&mode.to_le_bytes());
    }

    fn node_type(&self) -> Result<NodeType, FsError> {
        match self.mode() & 0xF000 {
            0x8000 => Ok(NodeType::File),
            0x4000 => Ok(NodeType::Directory),
            0xA000 => Ok(NodeType::Symlink),
            _ => Err(FsError::Unsupported),
        }
    }

    fn links(&self) -> u16 {
        u16::from_le_bytes([self.bytes[26], self.bytes[27]])
    }

    fn set_links(&mut self, links: u16) {
        self.bytes[26..28].copy_from_slice(&links.to_le_bytes());
    }

    fn flags(&self) -> u32 {
        u32::from_le_bytes(self.bytes[32..36].try_into().unwrap())
    }

    fn set_flags(&mut self, flags: u32) {
        self.bytes[32..36].copy_from_slice(&flags.to_le_bytes());
    }

    fn sector_count(&self) -> u32 {
        u32::from_le_bytes(self.bytes[28..32].try_into().unwrap())
    }

    fn set_sector_count(&mut self, count: u32) {
        self.bytes[28..32].copy_from_slice(&count.to_le_bytes());
    }

    fn add_sector_count(&mut self, count: u32) -> Result<(), FsError> {
        self.set_sector_count(
            self.sector_count()
                .checked_add(count)
                .ok_or(FsError::NoSpace)?,
        );
        Ok(())
    }

    fn block_pointer(&self, index: usize) -> Result<u32, FsError> {
        if index >= 15 {
            return Err(FsError::InvalidData);
        }
        read_u32(&self.bytes, EXT2_INODE_POINTERS_OFFSET + index * 4)
    }

    fn set_block_pointer(&mut self, index: usize, block: u32) -> Result<(), FsError> {
        if index >= 15 {
            return Err(FsError::InvalidData);
        }
        write_u32(
            &mut self.bytes,
            EXT2_INODE_POINTERS_OFFSET + index * 4,
            block,
        )
    }

    fn size(&self, feature_ro_compat: u32) -> Result<u64, FsError> {
        let low = read_u32(&self.bytes, 4)? as u64;
        let high = if self.node_type()? == NodeType::File && feature_ro_compat & 0x2 != 0 {
            read_u32(&self.bytes, 108)? as u64
        } else {
            0
        };
        Ok((high << 32) | low)
    }

    fn set_size(&mut self, size: u64, feature_ro_compat: u32) -> Result<(), FsError> {
        let high = size >> 32;
        if high != 0 && (self.node_type()? != NodeType::File || feature_ro_compat & 0x2 == 0) {
            return Err(FsError::NoSpace);
        }
        write_u32(&mut self.bytes, 4, size as u32)?;
        if self.node_type()? == NodeType::File && feature_ro_compat & 0x2 != 0 {
            write_u32(&mut self.bytes, 108, high as u32)?;
        }
        Ok(())
    }
}

fn locate_superblock(
    device: &dyn BlockDevice,
) -> Result<(u64, u64, [u8; EXT2_SUPERBLOCK_SIZE]), FsError> {
    let total_sectors = device.sector_count();
    if total_sectors < 4 {
        return Err(FsError::InvalidData);
    }
    let mut mbr = [0; SECTOR_SIZE];
    device
        .read_sectors(0, &mut mbr)
        .map_err(|_| FsError::IoError)?;
    if mbr[510..512] == [0x55, 0xAA] && mbr[450] == 0xEE {
        if let Some(root) = locate_gpt_ext2(device, total_sectors)? {
            return Ok(root);
        }
    }
    if mbr[510..512] == [0x55, 0xAA] {
        for index in 0..4 {
            let offset = 446 + index * 16;
            if mbr[offset + 4] != 0x83 {
                continue;
            }
            let start = read_u32(&mbr, offset + 8)? as u64;
            let sectors = read_u32(&mbr, offset + 12)? as u64;
            if sectors == 0
                || start
                    .checked_add(sectors)
                    .is_none_or(|end| end > total_sectors)
            {
                continue;
            }
            if let Some(superblock) = read_superblock(device, start, sectors)? {
                return Ok((start, sectors, superblock));
            }
        }
    }
    if let Some(superblock) = read_superblock(device, 0, total_sectors)? {
        return Ok((0, total_sectors, superblock));
    }
    Err(FsError::InvalidData)
}

fn locate_gpt_ext2(
    device: &dyn BlockDevice,
    total_sectors: u64,
) -> Result<Option<(u64, u64, [u8; EXT2_SUPERBLOCK_SIZE])>, FsError> {
    const LINUX_FS_GUID: [u8; 16] = [
        0xAF, 0x3D, 0xC6, 0x0F, 0x83, 0x84, 0x72, 0x47, 0x8E, 0x79, 0x3D, 0x69, 0xD8, 0x47, 0x7D,
        0xE4,
    ];
    let mut header = [0; SECTOR_SIZE];
    device
        .read_sectors(1, &mut header)
        .map_err(|_| FsError::IoError)?;
    if &header[..8] != b"EFI PART" {
        return Ok(None);
    }
    let entries_lba = u64::from_le_bytes(header[72..80].try_into().unwrap());
    let count = u32::from_le_bytes(header[80..84].try_into().unwrap()).min(4096);
    let size = u32::from_le_bytes(header[84..88].try_into().unwrap());
    if !(128..=512).contains(&size) || size % 8 != 0 {
        return Err(FsError::InvalidData);
    }
    let bytes = (count as u64)
        .checked_mul(size as u64)
        .ok_or(FsError::InvalidData)?;
    let sectors = bytes.div_ceil(SECTOR_SIZE as u64);
    if bytes > 2 * 1024 * 1024
        || entries_lba == 0
        || entries_lba
            .checked_add(sectors)
            .is_none_or(|end| end > total_sectors)
    {
        return Err(FsError::InvalidData);
    }
    let mut entries = alloc::vec![0u8; sectors as usize * SECTOR_SIZE];
    if !entries.is_empty() {
        device
            .read_sectors(entries_lba, &mut entries)
            .map_err(|_| FsError::IoError)?;
    }
    for index in 0..count as usize {
        let off = index * size as usize;
        let entry = &entries[off..off + size as usize];
        if entry[..16] != LINUX_FS_GUID {
            continue;
        }
        let start = u64::from_le_bytes(entry[32..40].try_into().unwrap());
        let last = u64::from_le_bytes(entry[40..48].try_into().unwrap());
        let Some(length) = last.checked_sub(start).and_then(|n| n.checked_add(1)) else {
            continue;
        };
        if length == 0
            || start
                .checked_add(length)
                .is_none_or(|end| end > total_sectors)
        {
            continue;
        }
        if let Some(superblock) = read_superblock(device, start, length)? {
            return Ok(Some((start, length, superblock)));
        }
    }
    Ok(None)
}
fn read_superblock(
    device: &dyn BlockDevice,
    partition_start: u64,
    partition_sectors: u64,
) -> Result<Option<[u8; EXT2_SUPERBLOCK_SIZE]>, FsError> {
    let superblock_lba = partition_start.checked_add(2).ok_or(FsError::IoError)?;
    let partition_end = partition_start
        .checked_add(partition_sectors)
        .ok_or(FsError::IoError)?;
    if partition_sectors < 4
        || superblock_lba
            .checked_add(2)
            .is_none_or(|end| end > partition_end)
    {
        return Ok(None);
    }
    let mut bytes = [0; EXT2_SUPERBLOCK_SIZE];
    device
        .read_sectors(superblock_lba, &mut bytes)
        .map_err(|_| FsError::IoError)?;
    if read_u16(&bytes, 56)? == EXT2_MAGIC {
        Ok(Some(bytes))
    } else {
        Ok(None)
    }
}

fn format_has_backup_superblock(group: u32) -> bool {
    group == 0 || group == 1 || [3, 5, 7].iter().any(|base| is_power_of(group, *base))
}

struct FormatProgress<'a> {
    written_bytes: u64,
    total_bytes: u64,
    callback: &'a mut dyn FnMut(u64, u64),
}

impl<'a> FormatProgress<'a> {
    fn new(total_bytes: u64, callback: &'a mut dyn FnMut(u64, u64)) -> Self {
        Self {
            written_bytes: 0,
            total_bytes,
            callback,
        }
    }

    fn report(&mut self) {
        (self.callback)(self.written_bytes, self.total_bytes);
    }

    fn record_write(&mut self, bytes: usize) -> Result<(), FsError> {
        self.written_bytes = self
            .written_bytes
            .checked_add(bytes as u64)
            .filter(|written| *written <= self.total_bytes)
            .ok_or(FsError::InvalidData)?;
        self.report();
        Ok(())
    }

    fn finish(&self) -> Result<(), FsError> {
        if self.written_bytes == self.total_bytes {
            Ok(())
        } else {
            Err(FsError::InvalidData)
        }
    }
}

fn write_format_block(
    device: &dyn BlockDevice,
    blocks_count: u32,
    block_size: usize,
    block: u32,
    data: &[u8],
    progress: &mut FormatProgress<'_>,
) -> Result<(), FsError> {
    if data.len() != block_size || block >= blocks_count || !block_size.is_multiple_of(SECTOR_SIZE)
    {
        return Err(FsError::InvalidData);
    }
    let sectors_per_block = (block_size / SECTOR_SIZE) as u64;
    let lba = (block as u64)
        .checked_mul(sectors_per_block)
        .ok_or(FsError::IoError)?;
    if lba
        .checked_add(sectors_per_block)
        .is_none_or(|end| end > device.sector_count())
    {
        return Err(FsError::IoError);
    }
    device
        .write_sectors(lba, data)
        .map_err(|_| FsError::IoError)?;
    progress.record_write(data.len())
}

fn write_format_zero_blocks(
    device: &dyn BlockDevice,
    blocks_count: u32,
    block_size: usize,
    first_block: u32,
    count: u32,
    progress: &mut FormatProgress<'_>,
) -> Result<(), FsError> {
    const ZERO_BUFFER_SIZE: usize = 32 * 1024;
    let blocks_per_chunk = (ZERO_BUFFER_SIZE / block_size).max(1);
    let zeroes = vec![0u8; blocks_per_chunk * block_size];
    let mut written = 0u32;
    while written < count {
        let chunk_blocks = (count - written).min(blocks_per_chunk as u32);
        let block = first_block.checked_add(written).ok_or(FsError::IoError)?;
        if block
            .checked_add(chunk_blocks)
            .is_none_or(|end| end > blocks_count)
        {
            return Err(FsError::IoError);
        }
        let sectors_per_block = (block_size / SECTOR_SIZE) as u64;
        let lba = (block as u64)
            .checked_mul(sectors_per_block)
            .ok_or(FsError::IoError)?;
        let byte_len = chunk_blocks as usize * block_size;
        device
            .write_sectors(lba, &zeroes[..byte_len])
            .map_err(|_| FsError::IoError)?;
        progress.record_write(byte_len)?;
        written += chunk_blocks;
    }
    Ok(())
}

fn parse_superblock(bytes: &[u8; EXT2_SUPERBLOCK_SIZE]) -> Result<Superblock, FsError> {
    if read_u16(bytes, 56)? != EXT2_MAGIC {
        return Err(FsError::InvalidData);
    }
    let revision = read_u32(bytes, 76)?;
    let block_log = read_u32(bytes, 24)?;
    if block_log > 2 {
        return Err(FsError::Unsupported);
    }
    let block_size = 1024usize << block_log;
    let blocks_count = read_u32(bytes, 4)?;
    let inodes_count = read_u32(bytes, 0)?;
    let first_data_block = read_u32(bytes, 20)?;
    let blocks_per_group = read_u32(bytes, 32)?;
    let inodes_per_group = read_u32(bytes, 40)?;
    if blocks_count == 0
        || inodes_count < EXT2_ROOT_INODE
        || first_data_block >= blocks_count
        || (block_size == 1024 && first_data_block != 1)
        || (block_size > 1024 && first_data_block != 0)
        || blocks_per_group == 0
        || inodes_per_group == 0
        || blocks_per_group as usize > block_size * 8
        || inodes_per_group as usize > block_size * 8
    {
        return Err(FsError::InvalidData);
    }
    let groups_count = blocks_count
        .checked_sub(first_data_block)
        .ok_or(FsError::InvalidData)?
        .div_ceil(blocks_per_group);
    if groups_count == 0 || groups_count > MAX_GROUPS {
        return Err(FsError::Unsupported);
    }
    if inodes_count as u64 > groups_count as u64 * inodes_per_group as u64 {
        return Err(FsError::InvalidData);
    }

    let inode_size = if revision == 0 {
        EXT2_GOOD_OLD_INODE_SIZE
    } else {
        read_u16(bytes, 88)? as usize
    };
    if inode_size < EXT2_GOOD_OLD_INODE_SIZE
        || inode_size > block_size
        || !inode_size.is_multiple_of(4)
        || block_size % inode_size != 0
    {
        return Err(FsError::Unsupported);
    }
    let feature_compat = if revision == 0 {
        0
    } else {
        read_u32(bytes, 92)?
    };
    let feature_incompat = if revision == 0 {
        0
    } else {
        read_u32(bytes, 96)?
    };
    let feature_ro_compat = if revision == 0 {
        0
    } else {
        read_u32(bytes, 100)?
    };
    if feature_compat & EXT2_JOURNAL_FEATURE != 0
        || feature_incompat & !EXT2_ALLOWED_INCOMPAT != 0
        || feature_ro_compat & !EXT2_ALLOWED_RO_COMPAT != 0
    {
        return Err(FsError::Unsupported);
    }
    let first_inode = if revision == 0 {
        11
    } else {
        read_u32(bytes, 84)?.max(11)
    };
    let reserved_gdt_blocks = if feature_compat & 0x10 != 0 {
        read_u16(bytes, 206)?
    } else {
        0
    };
    let group_desc_block = first_data_block
        .checked_add(1)
        .ok_or(FsError::InvalidData)?;

    Ok(Superblock {
        block_size,
        blocks_count,
        inodes_count,
        first_data_block,
        blocks_per_group,
        inodes_per_group,
        inode_size,
        first_inode,
        groups_count,
        feature_compat,
        feature_incompat,
        feature_ro_compat,
        reserved_gdt_blocks,
        group_desc_block,
    })
}

fn validate_name(name: &str) -> Result<(), FsError> {
    let bytes = decode_path_bytes(name)?;
    if bytes.is_empty()
        || bytes.len() > MAX_FILE_NAME
        || bytes.as_slice() == b"."
        || bytes.as_slice() == b".."
        || bytes.contains(&0)
        || bytes.contains(&b'/')
    {
        return Err(FsError::InvalidPath);
    }
    Ok(())
}

fn directory_record_size(name_length: usize) -> usize {
    (8 + name_length + 3) & !3
}

fn write_directory_record(
    data: &mut [u8],
    offset: usize,
    record_length: usize,
    inode_number: u32,
    name: &str,
    file_type: u8,
    has_file_type: bool,
) -> Result<(), FsError> {
    let name_bytes = decode_path_bytes(name)?;
    if name_bytes.len() > MAX_FILE_NAME
        || record_length < directory_record_size(name_bytes.len())
        || record_length > u16::MAX as usize
        || offset
            .checked_add(record_length)
            .is_none_or(|end| end > data.len())
    {
        return Err(FsError::InvalidData);
    }
    data[offset..offset + record_length].fill(0);
    write_u32(data, offset, inode_number)?;
    write_u16(data, offset + 4, record_length as u16)?;
    if has_file_type {
        data[offset + 6] = name_bytes.len() as u8;
        data[offset + 7] = file_type;
    } else {
        write_u16(data, offset + 6, name_bytes.len() as u16)?;
    }
    data[offset + 8..offset + 8 + name_bytes.len()].copy_from_slice(&name_bytes);
    Ok(())
}

fn write_free_directory_record(
    data: &mut [u8],
    offset: usize,
    record_length: usize,
) -> Result<(), FsError> {
    if record_length < 8 || record_length > u16::MAX as usize {
        return Err(FsError::InvalidData);
    }
    data[offset..offset + record_length].fill(0);
    write_u16(data, offset + 4, record_length as u16)
}

fn read_u16(bytes: &[u8], offset: usize) -> Result<u16, FsError> {
    let value = bytes.get(offset..offset + 2).ok_or(FsError::InvalidData)?;
    Ok(u16::from_le_bytes([value[0], value[1]]))
}

fn read_u32(bytes: &[u8], offset: usize) -> Result<u32, FsError> {
    let value = bytes.get(offset..offset + 4).ok_or(FsError::InvalidData)?;
    Ok(u32::from_le_bytes([value[0], value[1], value[2], value[3]]))
}

fn write_u16(bytes: &mut [u8], offset: usize, value: u16) -> Result<(), FsError> {
    let destination = bytes
        .get_mut(offset..offset + 2)
        .ok_or(FsError::InvalidData)?;
    destination.copy_from_slice(&value.to_le_bytes());
    Ok(())
}

fn write_u32(bytes: &mut [u8], offset: usize, value: u32) -> Result<(), FsError> {
    let destination = bytes
        .get_mut(offset..offset + 4)
        .ok_or(FsError::InvalidData)?;
    destination.copy_from_slice(&value.to_le_bytes());
    Ok(())
}

fn is_power_of(mut number: u32, base: u32) -> bool {
    if number == 0 {
        return false;
    }
    while number % base == 0 {
        number /= base;
    }
    number == 1
}

#[cfg(test)]
mod tests {
    use alloc::sync::Arc;
    use alloc::vec;
    use core::sync::atomic::{AtomicUsize, Ordering};
    use spin::Mutex;

    use super::{EXT2_FT_REG_FILE, EXT2_MAGIC, Ext2};
    use crate::fs::{FileSystem, FsError, NodeType, decode_path_bytes, encode_path_bytes};
    use crate::storage::block::{BlockDevice, SECTOR_SIZE};

    struct MemoryDisk {
        bytes: Mutex<alloc::vec::Vec<u8>>,
    }

    impl BlockDevice for MemoryDisk {
        fn name(&self) -> &str {
            "ext2-test"
        }

        fn sector_count(&self) -> u64 {
            (self.bytes.lock().len() / SECTOR_SIZE) as u64
        }

        fn read_sectors(
            &self,
            lba: u64,
            buffer: &mut [u8],
        ) -> Result<(), super::super::block::BlockError> {
            if !buffer.len().is_multiple_of(SECTOR_SIZE) {
                return Err(super::super::block::BlockError::InvalidBuffer);
            }
            let start = usize::try_from(lba)
                .ok()
                .and_then(|sector| sector.checked_mul(SECTOR_SIZE))
                .ok_or(super::super::block::BlockError::OutOfRange)?;
            let end = start
                .checked_add(buffer.len())
                .filter(|end| *end <= self.bytes.lock().len())
                .ok_or(super::super::block::BlockError::OutOfRange)?;
            buffer.copy_from_slice(&self.bytes.lock()[start..end]);
            Ok(())
        }

        fn write_sectors(
            &self,
            lba: u64,
            buffer: &[u8],
        ) -> Result<(), super::super::block::BlockError> {
            if !buffer.len().is_multiple_of(SECTOR_SIZE) {
                return Err(super::super::block::BlockError::InvalidBuffer);
            }
            let start = usize::try_from(lba)
                .ok()
                .and_then(|sector| sector.checked_mul(SECTOR_SIZE))
                .ok_or(super::super::block::BlockError::OutOfRange)?;
            let end = start
                .checked_add(buffer.len())
                .filter(|end| *end <= self.bytes.lock().len())
                .ok_or(super::super::block::BlockError::OutOfRange)?;
            self.bytes.lock()[start..end].copy_from_slice(buffer);
            Ok(())
        }
    }

    #[test]
    fn preserves_non_utf8_names_and_symlink_targets_on_disk() {
        let disk = test_disk();
        let mut filesystem = Ext2::mount(disk.clone()).unwrap();

        let raw_name = b"non-utf8-\xff-name";
        let encoded_name = encode_path_bytes(raw_name).unwrap();
        let path = alloc::format!("/{encoded_name}");
        filesystem.create_file(&path).unwrap();
        assert_eq!(
            filesystem.metadata(&path).unwrap().node_type,
            NodeType::File
        );
        assert!(
            filesystem
                .read_dir("/")
                .unwrap()
                .iter()
                .any(|entry| entry.name == encoded_name)
        );

        let raw_target = b"/tmp/target-\xfe";
        let encoded_target = encode_path_bytes(raw_target).unwrap();
        let link_name = encode_path_bytes(b"/raw-byte-link").unwrap();
        filesystem
            .create_symlink(&encoded_target, &link_name)
            .unwrap();
        let stored_target = filesystem.read_link(&link_name).unwrap();
        assert_eq!(decode_path_bytes(&stored_target).unwrap(), raw_target);

        let disk_bytes = disk.bytes.lock();
        assert!(
            disk_bytes
                .windows(raw_name.len())
                .any(|window| window == raw_name),
            "raw EXT2 filename bytes were not written to the directory block"
        );
        assert!(
            disk_bytes
                .windows(raw_target.len())
                .any(|window| window == raw_target),
            "raw EXT2 symlink target bytes were not written to the inode"
        );
        drop(disk_bytes);
        drop(filesystem);

        let remounted = Ext2::mount(disk).unwrap();
        assert_eq!(remounted.metadata(&path).unwrap().node_type, NodeType::File);
        assert!(
            remounted
                .read_dir("/")
                .unwrap()
                .iter()
                .any(|entry| entry.name == encoded_name)
        );
        assert_eq!(
            decode_path_bytes(&remounted.read_link(&link_name).unwrap()).unwrap(),
            raw_target
        );
    }

    #[test]
    fn writes_when_backup_superblock_counters_are_zeroed() {
        // mke2fs leaves the backup superblock counters at zero; only the
        // primary superblock is authoritative. Writing must still succeed.
        let disk = Arc::new(MemoryDisk {
            bytes: Mutex::new(vec![0; 160 * 1024 * 1024]),
        });
        Ext2::format(disk.as_ref()).expect("format");
        {
            let mut bytes = disk.bytes.lock();
            let backup = 32_768 * 4096 + 1024;
            bytes[backup + 12..backup + 20].fill(0);
        }
        let mut filesystem = Ext2::mount(disk).expect("mount");
        filesystem.create_file("/probe.txt").expect("create file");
        assert_eq!(filesystem.write("/probe.txt", 0, b"hello"), Ok(5));
        let mut read_back = [0u8; 5];
        assert_eq!(filesystem.read("/probe.txt", 0, &mut read_back), Ok(5));
        assert_eq!(&read_back, b"hello");
    }

    /// Bungkus disk uji sambil menghitung perintah baca yang benar-benar
    /// sampai ke perangkat.
    struct CountingDisk {
        inner: Arc<MemoryDisk>,
        read_calls: AtomicUsize,
        read_sectors: AtomicUsize,
    }

    impl CountingDisk {
        fn new(inner: Arc<MemoryDisk>) -> Self {
            Self {
                inner,
                read_calls: AtomicUsize::new(0),
                read_sectors: AtomicUsize::new(0),
            }
        }

        fn reset(&self) {
            self.read_calls.store(0, Ordering::SeqCst);
            self.read_sectors.store(0, Ordering::SeqCst);
        }
    }

    impl BlockDevice for CountingDisk {
        fn name(&self) -> &str {
            self.inner.name()
        }

        fn sector_count(&self) -> u64 {
            self.inner.sector_count()
        }

        fn read_sectors(
            &self,
            lba: u64,
            buffer: &mut [u8],
        ) -> Result<(), super::super::block::BlockError> {
            self.read_calls.fetch_add(1, Ordering::SeqCst);
            self.read_sectors
                .fetch_add(buffer.len() / SECTOR_SIZE, Ordering::SeqCst);
            self.inner.read_sectors(lba, buffer)
        }

        fn write_sectors(
            &self,
            lba: u64,
            buffer: &[u8],
        ) -> Result<(), super::super::block::BlockError> {
            self.inner.write_sectors(lba, buffer)
        }
    }

    #[test]
    fn reads_a_large_file_with_far_fewer_device_commands_than_blocks() {
        // Empat blok data 4 KiB dulu berarti sekitar enam perintah disk per
        // blok (inode, group descriptor, bitmap, blok indirect). Untuk rustc
        // ~140 MiB itu menjadi ratusan ribu perintah dan memakan menit; cache
        // metadata plus pembacaan run berurutan harus menurunkannya drastis.
        let disk = Arc::new(MemoryDisk {
            bytes: Mutex::new(vec![0; 8 * 1024 * 1024]),
        });
        Ext2::format(disk.as_ref()).expect("format");
        let counting = Arc::new(CountingDisk::new(disk));
        let mut filesystem = Ext2::mount(counting.clone()).expect("mount");

        let payload = vec![0x5A; 256 * 1024];
        filesystem.create_file("/big.bin").expect("create");
        filesystem.write("/big.bin", 0, &payload).expect("write");

        counting.reset();
        let mut read_back = vec![0u8; payload.len()];
        filesystem
            .read("/big.bin", 0, &mut read_back)
            .expect("read");
        assert_eq!(read_back, payload);
        let aligned_calls = counting.read_calls.load(Ordering::SeqCst);
        let aligned_sectors = counting.read_sectors.load(Ordering::SeqCst);
        let data_sectors = payload.len() / SECTOR_SIZE;
        assert!(aligned_sectors >= data_sectors);
        assert!(
            aligned_sectors <= data_sectors + 64,
            "pembacaan metadata menambah {} sektor",
            aligned_sectors - data_sectors
        );
        assert!(
            aligned_calls <= 12,
            "64 blok 256 KiB butuh {aligned_calls} perintah disk"
        );

        // Pembacaan tidak sejajar blok tetap harus mengembalikan byte yang benar.
        counting.reset();
        let mut slice = [0u8; 1000];
        filesystem
            .read("/big.bin", 123, &mut slice)
            .expect("read slice");
        assert!(slice.iter().all(|byte| *byte == 0x5A));
        assert!(counting.read_calls.load(Ordering::SeqCst) <= 4);
    }

    #[test]
    fn runtime_metadata_updates_touch_only_the_primary_copies() {
        // Alokasi blok tidak boleh menyalin counter ke setiap superblock/GDT
        // sparse. Dengan 2 grup (160 MiB) grup 1 punya salinan backup, dan
        // menulis file tidak boleh menyentuhnya sama sekali.
        let disk = Arc::new(MemoryDisk {
            bytes: Mutex::new(vec![0; 160 * 1024 * 1024]),
        });
        Ext2::format(disk.as_ref()).expect("format");
        let primary_before = disk.bytes.lock()[1024..2048].to_vec();
        let backup_offset = 32_768 * 4096;
        let backup_before = disk.bytes.lock()[backup_offset..backup_offset + 2048].to_vec();

        let mut filesystem = Ext2::mount(disk.clone()).expect("mount");
        filesystem.create_file("/probe.txt").expect("create file");
        filesystem
            .write("/probe.txt", 0, &vec![0x11; 64 * 1024])
            .expect("write");

        let bytes = disk.bytes.lock();
        assert_eq!(
            &bytes[backup_offset..backup_offset + 2048],
            &backup_before[..],
            "salinan superblock sparse tidak boleh ditulis saat runtime"
        );
        assert_ne!(
            &bytes[1024..2048],
            &primary_before[..],
            "superblock primer harus mencatat alokasi blok dan inode"
        );
    }

    fn test_disk() -> Arc<MemoryDisk> {
        let mut bytes = vec![0; 1024 * 1024];
        {
            let superblock = &mut bytes[1024..2048];
            put_u32(superblock, 0, 32);
            put_u32(superblock, 4, 1024);
            put_u32(superblock, 12, 1014);
            put_u32(superblock, 16, 22);
            put_u32(superblock, 20, 1);
            put_u32(superblock, 24, 0);
            put_u32(superblock, 32, 1023);
            put_u32(superblock, 40, 32);
            put_u16(superblock, 56, EXT2_MAGIC);
            put_u16(superblock, 58, 1);
            put_u32(superblock, 76, 1);
            put_u32(superblock, 84, 11);
            put_u16(superblock, 88, 128);
            put_u32(superblock, 96, 2);
            put_u32(superblock, 100, 1);
        }
        {
            let descriptor = &mut bytes[2 * 1024..2 * 1024 + 32];
            put_u32(descriptor, 0, 3);
            put_u32(descriptor, 4, 4);
            put_u32(descriptor, 8, 5);
            put_u16(descriptor, 12, 1014);
            put_u16(descriptor, 14, 22);
            put_u16(descriptor, 16, 1);
        }
        for block in 1..=9 {
            let bit = block - 1;
            bytes[3 * 1024 + bit / 8] |= 1 << (bit % 8);
        }
        for inode in 1..=10 {
            let bit = inode - 1;
            bytes[4 * 1024 + bit / 8] |= 1 << (bit % 8);
        }
        {
            let root = &mut bytes[5 * 1024 + 128..5 * 1024 + 256];
            put_u16(root, 0, 0x41ED);
            put_u32(root, 4, 1024);
            put_u16(root, 26, 2);
            put_u32(root, 28, 2);
            put_u32(root, 40, 9);
        }
        {
            let root_dir = &mut bytes[9 * 1024..10 * 1024];
            write_test_dirent(root_dir, 0, 12, 2, b".");
            write_test_dirent(root_dir, 12, 1012, 2, b"..");
        }
        Arc::new(MemoryDisk {
            bytes: Mutex::new(bytes),
        })
    }

    fn put_u16(bytes: &mut [u8], offset: usize, value: u16) {
        bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }

    fn put_u32(bytes: &mut [u8], offset: usize, value: u32) {
        bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn write_test_dirent(
        block: &mut [u8],
        offset: usize,
        record_length: usize,
        inode: u32,
        name: &[u8],
    ) {
        put_u32(block, offset, inode);
        put_u16(block, offset + 4, record_length as u16);
        block[offset + 6] = name.len() as u8;
        block[offset + 7] = 2;
        block[offset + 8..offset + 8 + name.len()].copy_from_slice(name);
    }

    #[test]
    fn formats_ext2_and_persists_files_after_remount() {
        let disk = Arc::new(MemoryDisk {
            bytes: Mutex::new(vec![0; 64 * 1024 * 1024]),
        });

        let mut progress_updates = alloc::vec::Vec::new();
        Ext2::format_with_progress(disk.as_ref(), |written, total| {
            progress_updates.push((written, total));
        })
        .unwrap();
        assert!(!progress_updates.is_empty());
        assert_eq!(
            progress_updates.first().copied(),
            Some((0, progress_updates[0].1))
        );
        assert!(
            progress_updates
                .windows(2)
                .all(|pair| pair[0].0 <= pair[1].0)
        );
        let (written, total) = *progress_updates.last().unwrap();
        assert_eq!(written, total);
        assert!(total > 0);

        let mut filesystem = Ext2::mount(disk.clone()).unwrap();
        assert_eq!(
            filesystem.metadata("/").unwrap().node_type,
            NodeType::Directory
        );
        filesystem.create_dir("/etc").unwrap();
        filesystem.create_file("/etc/octagram-root").unwrap();
        let marker = b"OCTAGRAM-OS persistent root v1\nfilesystem=ext2\n";
        assert_eq!(
            filesystem.write("/etc/octagram-root", 0, marker).unwrap(),
            marker.len()
        );
        drop(filesystem);

        let remounted = Ext2::mount(disk).unwrap();
        let mut actual = vec![0; marker.len()];
        assert_eq!(
            remounted
                .read("/etc/octagram-root", 0, &mut actual)
                .unwrap(),
            marker.len()
        );
        assert_eq!(actual, marker);
        assert_eq!(
            remounted.metadata("/etc").unwrap().node_type,
            NodeType::Directory
        );
    }

    #[test]
    fn inode_mtime_is_created_updated_and_persisted() {
        let disk = test_disk();
        let mut filesystem = Ext2::mount(disk.clone()).unwrap();
        filesystem.create_file("/mtime").unwrap();
        let created = filesystem.metadata("/mtime").unwrap().modified.unwrap();

        filesystem.write("/mtime", 0, b"hello").unwrap();
        let written = filesystem.metadata("/mtime").unwrap().modified.unwrap();
        assert!(written > created);

        let entry = filesystem
            .read_dir("/")
            .unwrap()
            .into_iter()
            .find(|entry| entry.name == "mtime")
            .unwrap();
        assert_eq!(entry.metadata.modified, Some(written));
        drop(filesystem);

        let remounted = Ext2::mount(disk).unwrap();
        assert_eq!(
            remounted.metadata("/mtime").unwrap().modified,
            Some(written)
        );
    }

    #[test]
    fn renames_files_and_refuses_unsafe_directory_moves() {
        let disk = test_disk();
        let mut filesystem = Ext2::mount(disk.clone()).unwrap();
        filesystem.create_dir("/src").unwrap();
        filesystem.create_dir("/build").unwrap();
        filesystem.create_file("/src/main.c").unwrap();
        let source = b"int main(void){return 0;}\n";
        assert_eq!(
            filesystem.write("/src/main.c", 0, source).unwrap(),
            source.len()
        );

        filesystem.rename("/src/main.c", "/src/program.c").unwrap();
        assert!(filesystem.metadata("/src/main.c").is_err());
        let mut data = [0u8; 26];
        assert_eq!(filesystem.read("/src/program.c", 0, &mut data).unwrap(), 26);
        assert_eq!(&data, source);

        filesystem
            .rename("/src/program.c", "/build/program.c")
            .unwrap();
        assert!(filesystem.metadata("/src/program.c").is_err());
        assert_eq!(filesystem.metadata("/build/program.c").unwrap().len, 26);

        filesystem.create_dir("/build/directory-target").unwrap();
        assert_eq!(
            filesystem.rename("/build/program.c", "/build/directory-target"),
            Err(FsError::IsDirectory)
        );
        assert_eq!(filesystem.metadata("/build/program.c").unwrap().len, 26);

        filesystem.create_file("/build/other.c").unwrap();
        filesystem
            .write("/build/other.c", 0, b"old artifact")
            .unwrap();
        filesystem
            .rename("/build/program.c", "/build/other.c")
            .expect("replace existing build artifact");
        assert!(filesystem.metadata("/build/program.c").is_err());
        let mut replaced_data = [0u8; 26];
        assert_eq!(
            filesystem
                .read("/build/other.c", 0, &mut replaced_data)
                .unwrap(),
            26
        );
        assert_eq!(&replaced_data, source);
        assert_eq!(
            filesystem.rename("/src", "/build/src"),
            Err(FsError::Unsupported)
        );
        filesystem.rename("/src", "/source").unwrap();
        drop(filesystem);

        let remounted = Ext2::mount(disk).unwrap();
        assert_eq!(
            remounted.metadata("/source").unwrap().node_type,
            NodeType::Directory
        );
        let mut data = [0u8; 26];
        assert_eq!(remounted.read("/build/other.c", 0, &mut data).unwrap(), 26);
        assert_eq!(&data, source);
    }

    #[test]
    fn renaming_a_path_to_itself_requires_the_source_to_exist() {
        let disk = test_disk();
        let mut filesystem = Ext2::mount(disk).unwrap();

        assert_eq!(
            filesystem.rename("/missing", "/missing"),
            Err(FsError::NotFound)
        );

        filesystem.create_file("/present").unwrap();
        filesystem.rename("/present", "/present").unwrap();
        assert_eq!(
            filesystem.metadata("/present").unwrap().node_type,
            NodeType::File
        );
    }

    #[test]
    fn renaming_one_hard_link_over_another_link_to_same_inode_is_noop() {
        let disk = test_disk();
        let mut filesystem = Ext2::mount(disk).unwrap();
        filesystem.create_file("/source").unwrap();
        filesystem.write("/source", 0, b"shared inode").unwrap();
        let (inode_number, mut inode) = filesystem.lookup_inode("/source").unwrap();
        inode.set_links(2);
        filesystem.write_inode(inode_number, &inode).unwrap();
        filesystem
            .insert_directory_entry(2, "alias", inode_number, EXT2_FT_REG_FILE)
            .unwrap();

        filesystem.rename("/source", "/alias").unwrap();

        assert_eq!(filesystem.lookup_inode("/source").unwrap().0, inode_number);
        assert_eq!(filesystem.lookup_inode("/alias").unwrap().0, inode_number);
        assert_eq!(filesystem.read_inode(inode_number).unwrap().links(), 2);
        let mut bytes = [0; 12];
        assert_eq!(filesystem.read("/source", 0, &mut bytes).unwrap(), 12);
        assert_eq!(&bytes, b"shared inode");
    }

    #[test]
    fn hard_links_share_inode_and_keep_data_until_last_name_is_removed() {
        let disk = test_disk();
        let mut filesystem = Ext2::mount(disk.clone()).unwrap();
        filesystem.create_file("/original").unwrap();
        filesystem
            .write("/original", 0, b"shared artifact")
            .unwrap();
        filesystem.hard_link("/original", "/alias").unwrap();

        let original_inode = filesystem.lookup_inode("/original").unwrap().0;
        let alias_inode = filesystem.lookup_inode("/alias").unwrap().0;
        assert_eq!(original_inode, alias_inode);
        assert_eq!(filesystem.read_inode(original_inode).unwrap().links(), 2);
        assert_eq!(
            filesystem.hard_link("/original", "/alias"),
            Err(FsError::AlreadyExists)
        );
        assert_eq!(
            filesystem.hard_link("/missing", "/missing-alias"),
            Err(FsError::NotFound)
        );
        filesystem.create_dir("/directory").unwrap();
        assert_eq!(
            filesystem.hard_link("/directory", "/directory-alias"),
            Err(FsError::Unsupported)
        );

        filesystem.write("/alias", 0, b"updated").unwrap();
        let mut contents = [0u8; 15];
        assert_eq!(filesystem.read("/original", 0, &mut contents), Ok(15));
        assert_eq!(&contents, b"updatedartifact");

        filesystem.remove("/original").unwrap();
        assert_eq!(filesystem.read_inode(alias_inode).unwrap().links(), 1);
        drop(filesystem);

        let mut remounted = Ext2::mount(disk).unwrap();
        assert_eq!(remounted.lookup_inode("/alias").unwrap().0, alias_inode);
        let mut persisted = [0u8; 15];
        assert_eq!(remounted.read("/alias", 0, &mut persisted), Ok(15));
        assert_eq!(&persisted, b"updatedartifact");

        remounted.create_symlink("/alias", "/symbolic").unwrap();
        remounted.hard_link("/symbolic", "/symbolic-alias").unwrap();
        let symbolic_inode = remounted.lookup_inode("/symbolic").unwrap().0;
        assert_eq!(
            remounted.lookup_inode("/symbolic-alias").unwrap().0,
            symbolic_inode
        );
        assert_eq!(remounted.read_link("/symbolic-alias").unwrap(), "/alias");
        assert_eq!(remounted.read_inode(symbolic_inode).unwrap().links(), 2);
    }

    #[test]
    fn mounts_reads_writes_and_truncates_files() {
        let disk = test_disk();
        let mut ext2 = Ext2::mount(disk.clone()).unwrap();
        ext2.create_file("/note").unwrap();
        assert_eq!(
            ext2.read_dir("/")
                .unwrap()
                .iter()
                .filter(|entry| entry.name == "note")
                .count(),
            1
        );
        assert_eq!(ext2.write("/note", 0, b"hello").unwrap(), 5);
        assert_eq!(ext2.write("/note", 1300, b"end").unwrap(), 3);

        let mut data = vec![0xFF; 1303];
        assert_eq!(ext2.read("/note", 0, &mut data).unwrap(), 1303);
        assert_eq!(&data[..5], b"hello");
        assert!(data[5..1300].iter().all(|byte| *byte == 0));
        assert_eq!(&data[1300..], b"end");

        ext2.truncate("/note", 2).unwrap();
        let mut short = [0; 8];
        assert_eq!(ext2.read("/note", 0, &mut short).unwrap(), 2);
        assert_eq!(&short[..2], b"he");
        ext2.truncate("/note", 0).unwrap();
        assert_eq!(ext2.metadata("/note").unwrap().len, 0);
        drop(ext2);

        let remounted = Ext2::mount(disk).unwrap();
        assert_eq!(remounted.metadata("/note").unwrap().len, 0);
    }

    #[test]
    fn supports_indirect_blocks_and_reclaims_them_on_truncate() {
        let disk = test_disk();
        let mut ext2 = Ext2::mount(disk.clone()).unwrap();
        ext2.create_file("/large").unwrap();
        let offset = 12 * 1024;
        ext2.write("/large", offset, b"x").unwrap();
        let mut byte = [0];
        assert_eq!(ext2.read("/large", offset, &mut byte).unwrap(), 1);
        assert_eq!(byte, [b'x']);

        ext2.truncate("/large", 0).unwrap();
        drop(ext2);
        let bytes = disk.bytes.lock();
        assert_eq!(
            u32::from_le_bytes(bytes[1024 + 12..1024 + 16].try_into().unwrap()),
            1014
        );
    }

    #[test]
    fn supports_double_indirect_file_blocks() {
        let disk = test_disk();
        let mut ext2 = Ext2::mount(disk.clone()).unwrap();
        ext2.create_file("/double").unwrap();
        let offset = (12 + 1024 / 4) * 1024;
        ext2.write("/double", offset, b"d").unwrap();
        let mut byte = [0];
        assert_eq!(ext2.read("/double", offset, &mut byte).unwrap(), 1);
        assert_eq!(byte, [b'd']);
        ext2.truncate("/double", 0).unwrap();
        drop(ext2);

        let bytes = disk.bytes.lock();
        assert_eq!(
            u32::from_le_bytes(bytes[1024 + 12..1024 + 16].try_into().unwrap()),
            1014
        );
    }

    #[test]
    fn creates_links_and_directories_and_refuses_nonempty_removal() {
        let mut ext2 = Ext2::mount(test_disk()).unwrap();
        ext2.create_dir("/docs").unwrap();
        ext2.create_file("/docs/readme").unwrap();
        ext2.set_permissions("/docs/readme", 0o600).unwrap();
        assert_eq!(ext2.metadata("/docs/readme").unwrap().permissions, 0o600);
        assert_eq!(ext2.read_dir("/docs").unwrap().len(), 1);
        ext2.create_symlink("/docs/readme", "/readme-link").unwrap();
        assert_eq!(ext2.read_link("/readme-link").unwrap(), "/docs/readme");
        assert_eq!(ext2.remove("/docs"), Err(FsError::DirectoryNotEmpty));
        assert_eq!(
            ext2.metadata("/docs").unwrap().node_type,
            NodeType::Directory
        );
        ext2.remove("/docs/readme").unwrap();
        ext2.remove("/readme-link").unwrap();
        ext2.remove("/docs").unwrap();
        assert_eq!(ext2.metadata("/docs"), Err(FsError::NotFound));
    }

    #[test]
    fn mounts_ext2_in_a_primary_mbr_partition() {
        let source = test_disk();
        let source_bytes = source.bytes.lock().clone();
        let partition_start = 8 * SECTOR_SIZE;
        let mut bytes = vec![0; partition_start + source_bytes.len()];
        bytes[510..512].copy_from_slice(&[0x55, 0xAA]);
        let partition = 446;
        bytes[partition + 4] = 0x83;
        bytes[partition + 8..partition + 12].copy_from_slice(&8u32.to_le_bytes());
        bytes[partition + 12..partition + 16]
            .copy_from_slice(&((source_bytes.len() / SECTOR_SIZE) as u32).to_le_bytes());
        bytes[partition_start..].copy_from_slice(&source_bytes);
        let disk = Arc::new(MemoryDisk {
            bytes: Mutex::new(bytes),
        });

        let ext2 = Ext2::mount(disk).unwrap();
        assert_eq!(ext2.metadata("/").unwrap().node_type, NodeType::Directory);
    }
}

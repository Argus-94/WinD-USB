// DD mode: write a hybrid ISO (Linux and most other OSes) to the drive as-is.
//
// Only images built to be written raw are accepted: a "hybrid" ISO carries,
// besides the ISO 9660 filesystem and its El Torito (CD) boot record, a disk
// boot sector with a partition table (MBR and/or GPT) in its first 32 KiB.
// That's what makes it boot from a USB stick. Plain ISOs (Windows, data
// discs) leave that area empty, and written raw they would not boot, so they
// are refused.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::block::BlockDevice;
use crate::flash::Reporter;
use crate::log;
use crate::util::Crc32;

const ISO_SECTOR: u64 = 2048;
const MIB: u64 = 1024 * 1024;

/// A hybrid ISO that can be written in DD mode.
#[derive(Debug)]
pub struct ImageInfo {
    /// Volume label, e.g. "Pop_OS_26.04_amd64".
    pub label: String,
    pub size: u64,
    pub gpt: bool,
}

fn trailing_clear_range(block_count: u64, block_size: u64, image_size: u64) -> (u64, u64) {
    let tail_blocks = (MIB / block_size).min(block_count);
    let tail_start = block_count - tail_blocks;
    let image_blocks = image_size.div_ceil(block_size);
    let start = tail_start.max(image_blocks);
    (start, block_count.saturating_sub(start))
}

/// Is this a bootable hybrid ISO? Err(untranslated reason) if not.
pub fn probe(file: &File) -> Result<ImageInfo, String> {
    let size = file.metadata().map_err(|e| e.to_string())?.len();
    let mut head = vec![0u8; 64 * 1024];
    if size < head.len() as u64 {
        return Err("The file is too small to be an ISO".into());
    }
    file.read_exact_at(&mut head, 0)
        .map_err(|e| e.to_string())?;

    // ISO 9660 volume descriptors from sector 16: a primary (1) and an El Torito boot record (0).
    let mut label = None;
    let mut el_torito = false;
    for i in 16..32 {
        let d = &head[i * ISO_SECTOR as usize..(i + 1) * ISO_SECTOR as usize];
        if &d[1..6] != b"CD001" {
            break;
        }
        match d[0] {
            0 if d[7..30].starts_with(b"EL TORITO SPECIFICATION") => el_torito = true,
            1 => label = Some(String::from_utf8_lossy(&d[40..72]).trim().to_string()),
            255 => break,
            _ => {}
        }
    }
    let Some(label) = label else {
        return Err("Not an ISO image".into());
    };
    if !el_torito {
        return Err("This ISO is not bootable".into());
    }

    // The hybrid part: a disk boot sector with partitions that fit in the image.
    let sectors = size / 512;
    let mbr_ok = head[510] == 0x55 && head[511] == 0xAA;
    let gpt = has_valid_gpt(file, size);
    let mut mbr_partitions = 0;
    if mbr_ok {
        for e in head[446..510].chunks_exact(16) {
            let kind = e[4];
            let start = u32::from_le_bytes(e[8..12].try_into().unwrap()) as u64;
            let count = u32::from_le_bytes(e[12..16].try_into().unwrap()) as u64;
            if kind == 0 || count == 0 {
                continue;
            }
            // 0xEE (protective GPT) may claim the whole disk; others must lie inside the image.
            if kind != 0xEE && start + count > sectors + 2048 {
                return Err("The ISO's partition table is not valid".into());
            }
            if kind != 0xEE {
                mbr_partitions += 1;
            }
        }
    }
    if !mbr_ok || (mbr_partitions == 0 && !gpt) {
        return Err(
            "Not a Windows ISO, and not a hybrid ISO that can be written in DD mode".into(),
        );
    }
    Ok(ImageInfo { label, size, gpt })
}

/// Validate the primary GPT header and partition array before treating an
/// image as hybrid. A signature alone is not evidence of a usable partition map.
fn has_valid_gpt(file: &File, image_size: u64) -> bool {
    const SECTOR: u64 = 512;
    const HEADER_MIN: usize = 92;
    const MAX_ARRAY_BYTES: u64 = 16 * 1024 * 1024;

    let sectors = image_size / SECTOR;
    let mut header_sector = [0u8; SECTOR as usize];
    if sectors < 2
        || file.read_exact_at(&mut header_sector, SECTOR).is_err()
        || &header_sector[..8] != b"EFI PART"
    {
        return false;
    }
    let header_size = u32::from_le_bytes(header_sector[12..16].try_into().unwrap()) as usize;
    if !(HEADER_MIN..=SECTOR as usize).contains(&header_size)
        || u32::from_le_bytes(header_sector[8..12].try_into().unwrap()) != 0x0001_0000
        || header_sector[20..24].iter().any(|byte| *byte != 0)
        || header_sector[56..72].iter().all(|byte| *byte == 0)
    {
        return false;
    }
    let expected_header_crc = u32::from_le_bytes(header_sector[16..20].try_into().unwrap());
    let mut header = header_sector[..header_size].to_vec();
    header[16..20].fill(0);
    if crate::util::crc32(&header) != expected_header_crc {
        return false;
    }

    let current_lba = u64::from_le_bytes(header_sector[24..32].try_into().unwrap());
    let backup_lba = u64::from_le_bytes(header_sector[32..40].try_into().unwrap());
    let first_usable = u64::from_le_bytes(header_sector[40..48].try_into().unwrap());
    let last_usable = u64::from_le_bytes(header_sector[48..56].try_into().unwrap());
    let entries_lba = u64::from_le_bytes(header_sector[72..80].try_into().unwrap());
    let entry_count = u32::from_le_bytes(header_sector[80..84].try_into().unwrap()) as u64;
    let entry_size = u32::from_le_bytes(header_sector[84..88].try_into().unwrap()) as u64;
    let entries_crc = u32::from_le_bytes(header_sector[88..92].try_into().unwrap());
    if current_lba != 1
        || backup_lba <= current_lba
        || backup_lba >= sectors
        || first_usable < 2
        || first_usable > last_usable
        || last_usable >= backup_lba
        || entries_lba < 2
        || entry_count == 0
        || entry_size < 128
        || !entry_size.is_multiple_of(8)
    {
        return false;
    }
    let Some(array_bytes) = entry_count.checked_mul(entry_size) else {
        return false;
    };
    let Some(array_start) = entries_lba.checked_mul(SECTOR) else {
        return false;
    };
    let Some(array_end) = array_start.checked_add(array_bytes) else {
        return false;
    };
    let Some(array_sectors) = array_bytes.checked_add(SECTOR - 1).map(|n| n / SECTOR) else {
        return false;
    };
    if array_bytes > MAX_ARRAY_BYTES
        || array_end > image_size
        || entries_lba
            .checked_add(array_sectors)
            .is_none_or(|end| end > first_usable)
    {
        return false;
    }

    let mut entries = vec![0u8; array_bytes as usize];
    if file.read_exact_at(&mut entries, array_start).is_err()
        || crate::util::crc32(&entries) != entries_crc
    {
        return false;
    }
    let mut has_partition = false;
    for entry in entries.chunks_exact(entry_size as usize) {
        if entry[..16].iter().all(|byte| *byte == 0) {
            continue;
        }
        let first = u64::from_le_bytes(entry[32..40].try_into().unwrap());
        let last = u64::from_le_bytes(entry[40..48].try_into().unwrap());
        if first < first_usable || first > last || last > last_usable || last >= sectors {
            return false;
        }
        has_partition = true;
    }
    has_partition
}

/// Writes the image to the start of the drive. Also clears the drive's last
/// MiB, so a backup GPT left by an earlier format can't confuse firmware.
pub fn write(
    dev: &mut dyn BlockDevice,
    file: &File,
    info: &ImageInfo,
    cancel: &AtomicBool,
    rep: &dyn Reporter,
) -> Result<(), String> {
    const WRITE_FAIL: &str = "Drive removed or error while writing image.";
    let fail = |e: io::Error| -> String {
        if cancel.load(Ordering::Relaxed) || e.kind() == io::ErrorKind::Interrupted {
            return "Cancelled".into();
        }
        log("dd", &format!("{}: {}", WRITE_FAIL, e));
        WRITE_FAIL.into()
    };
    let bs = dev.block_size() as u64;
    let capacity = dev.size_bytes();
    if info.size > capacity {
        return Err(format!(
            "USB drive is too small: needs {} MB, has {} MB",
            info.size.div_ceil(MIB),
            capacity / MIB
        ));
    }
    log(
        "dd",
        &format!(
            "writing {:?} ({} bytes, gpt={}) as-is",
            info.label, info.size, info.gpt
        ),
    );

    let total_mb = info.size as f64 / MIB as f64;
    rep.progress(&format!("Writing image: 0 / {:.0} MB", total_mb), 0.0);
    let (clear_start, clear_blocks) = trailing_clear_range(dev.block_count(), bs, info.size);
    if cancel.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    if clear_blocks > 0 {
        dev.zero_blocks(clear_start, clear_blocks).map_err(fail)?;
    }
    if cancel.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }

    let chunk = 4 * MIB;
    let mut buf = vec![0u8; chunk as usize];
    let mut expected_crc = Crc32::new();
    let mut pos = 0u64;
    while pos < info.size {
        if cancel.load(Ordering::Relaxed) {
            return Err("Cancelled".into());
        }
        let n = chunk.min(info.size - pos);
        file.read_exact_at(&mut buf[..n as usize], pos)
            .map_err(|e| e.to_string())?;
        expected_crc.update(&buf[..n as usize]);
        unsafe {
            libc::posix_fadvise(
                file.as_raw_fd(),
                pos as libc::off_t,
                n as libc::off_t,
                libc::POSIX_FADV_DONTNEED,
            );
        }
        // Pad the last piece to a whole block.
        let padded = n.div_ceil(bs) * bs;
        buf[n as usize..padded as usize].fill(0);
        dev.write_blocks(pos / bs, &buf[..padded as usize])
            .map_err(fail)?;
        pos += n;
        rep.progress(
            &format!(
                "Writing image: {:.0} / {:.0} MB",
                pos as f64 / MIB as f64,
                total_mb
            ),
            0.97 * pos as f64 / info.size as f64,
        );
    }
    if cancel.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    rep.pulse("Finishing writes, please don't unplug...");
    dev.flush().map_err(|e| {
        log("dd", &format!("flush: {}", e));
        "Drive disconnected during final sync.".to_string()
    })?;

    let mut actual_crc = Crc32::new();
    let mut verified = 0u64;
    while verified < info.size {
        if cancel.load(Ordering::Relaxed) {
            return Err("Cancelled".into());
        }
        let data_len = (info.size - verified).min(buf.len() as u64) as usize;
        let read_len = (data_len as u64).div_ceil(bs) * bs;
        dev.read_blocks(verified / bs, &mut buf[..read_len as usize])
            .map_err(|e| {
                if cancel.load(Ordering::Relaxed) {
                    return "Cancelled".to_string();
                }
                log(
                    "dd",
                    &format!("read-back verification at byte {} failed: {}", verified, e),
                );
                "Could not verify written data on the USB drive.".to_string()
            })?;
        actual_crc.update(&buf[..data_len]);
        verified += data_len as u64;
        let fraction = 0.97 + 0.03 * verified as f64 / info.size as f64;
        rep.progress("Verifying written data...", fraction.min(1.0));
    }
    if actual_crc.finish() != expected_crc.finish() {
        log("dd", "read-back CRC mismatch");
        return Err("USB drive verification failed. Read-back data does not match the ISO.".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{probe, trailing_clear_range, write, ImageInfo, MIB};
    use crate::block::{BlockDevice, FileDevice};
    use crate::flash::Reporter;
    use std::fs::{self, File, OpenOptions};
    use std::io::{self, Write};
    use std::path::PathBuf;
    use std::sync::atomic::AtomicBool;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temporary_file(suffix: &str) -> (PathBuf, File) {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "windusb-dd-{}-{}-{}",
            std::process::id(),
            nonce,
            suffix
        ));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        (path, file)
    }

    fn bootable_iso() -> Vec<u8> {
        let mut image = vec![0u8; 64 * 1024];
        let pvd_start = 16 * 2048;
        image[pvd_start] = 1;
        image[pvd_start + 1..pvd_start + 6].copy_from_slice(b"CD001");
        image[pvd_start + 6] = 1;
        image[pvd_start + 40..pvd_start + 72].fill(b' ');
        image[pvd_start + 40..pvd_start + 48].copy_from_slice(b"TEST-ISO");

        let boot_start = 17 * 2048;
        image[boot_start] = 0;
        image[boot_start + 1..boot_start + 6].copy_from_slice(b"CD001");
        image[boot_start + 6] = 1;
        let catalog_id = b"EL TORITO SPECIFICATION";
        image[boot_start + 7..boot_start + 7 + catalog_id.len()].copy_from_slice(catalog_id);

        image[510] = 0x55;
        image[511] = 0xAA;
        image[446 + 4] = 0xEE;
        image[446 + 8..446 + 12].copy_from_slice(&1u32.to_le_bytes());
        image[446 + 12..446 + 16].copy_from_slice(&127u32.to_le_bytes());

        let terminator_start = 18 * 2048;
        image[terminator_start] = 255;
        image[terminator_start + 1..terminator_start + 6].copy_from_slice(b"CD001");
        image[terminator_start + 6] = 1;
        image
    }

    fn add_valid_gpt(image: &mut [u8]) {
        let entries = &mut image[2 * 512..2 * 512 + 128];
        entries[..16].fill(0x11);
        entries[32..40].copy_from_slice(&40u64.to_le_bytes());
        entries[40..48].copy_from_slice(&60u64.to_le_bytes());
        let entries_crc = crate::util::crc32(entries);

        let header = &mut image[512..1024];
        header[..8].copy_from_slice(b"EFI PART");
        header[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        header[12..16].copy_from_slice(&92u32.to_le_bytes());
        header[24..32].copy_from_slice(&1u64.to_le_bytes());
        header[32..40].copy_from_slice(&127u64.to_le_bytes());
        header[40..48].copy_from_slice(&34u64.to_le_bytes());
        header[48..56].copy_from_slice(&120u64.to_le_bytes());
        header[56..72].fill(0x22);
        header[72..80].copy_from_slice(&2u64.to_le_bytes());
        header[80..84].copy_from_slice(&1u32.to_le_bytes());
        header[84..88].copy_from_slice(&128u32.to_le_bytes());
        header[88..92].copy_from_slice(&entries_crc.to_le_bytes());
        let header_crc = crate::util::crc32(&header[..92]);
        header[16..20].copy_from_slice(&header_crc.to_le_bytes());
    }

    fn probe_test_image(image: &[u8]) -> Result<ImageInfo, String> {
        let (path, mut file) = temporary_file("probe.iso");
        file.write_all(image).unwrap();
        let result = probe(&file);
        drop(file);
        fs::remove_file(path).unwrap();
        result
    }

    struct QuietReporter;

    impl Reporter for QuietReporter {
        fn progress(&self, _: &str, _: f64) {}
        fn pulse(&self, _: &str) {}
    }

    #[test]
    fn dd_probe_rejects_a_gpt_signature_without_a_valid_header_or_partitions() {
        let mut image = bootable_iso();
        image[512..520].copy_from_slice(b"EFI PART");

        assert!(probe_test_image(&image).is_err());
    }

    #[test]
    fn dd_probe_rejects_a_gpt_with_a_corrupt_partition_array_crc() {
        let mut image = bootable_iso();
        add_valid_gpt(&mut image);
        image[2 * 512 + 40] ^= 1;

        assert!(probe_test_image(&image).is_err());
    }

    #[test]
    fn dd_probe_accepts_a_valid_gpt_with_an_in_bounds_partition() {
        let mut image = bootable_iso();
        add_valid_gpt(&mut image);

        let info = probe_test_image(&image).expect("valid hybrid ISO should be accepted");
        assert!(info.gpt);
        assert_eq!(info.label, "TEST-ISO");
    }

    struct CorruptingDevice {
        inner: FileDevice,
        corrupt_first_write: bool,
    }

    impl BlockDevice for CorruptingDevice {
        fn block_size(&self) -> u32 {
            self.inner.block_size()
        }
        fn block_count(&self) -> u64 {
            self.inner.block_count()
        }
        fn read_blocks(&mut self, lba: u64, buf: &mut [u8]) -> io::Result<()> {
            self.inner.read_blocks(lba, buf)
        }
        fn write_blocks(&mut self, lba: u64, buf: &[u8]) -> io::Result<()> {
            if self.corrupt_first_write && lba == 0 && !buf.is_empty() {
                self.corrupt_first_write = false;
                let mut damaged = buf.to_vec();
                damaged[0] ^= 1;
                self.inner.write_blocks(lba, &damaged)
            } else {
                self.inner.write_blocks(lba, buf)
            }
        }
        fn flush(&mut self) -> io::Result<()> {
            self.inner.flush()
        }
    }

    fn flash_test_image(corrupt: bool) -> (Result<(), String>, PathBuf, PathBuf) {
        let (image_path, mut image) = temporary_file("iso");
        let bytes: Vec<u8> = (0usize..65_539)
            .map(|n| (n.wrapping_mul(37) % 251) as u8)
            .collect();
        image.write_all(&bytes).unwrap();

        let (device_path, device_file) = temporary_file("device");
        device_file.set_len(3 * MIB).unwrap();
        let inner = FileDevice::new(device_file, 512).unwrap();
        let mut device = CorruptingDevice {
            inner,
            corrupt_first_write: corrupt,
        };
        let result = write(
            &mut device,
            &image,
            &ImageInfo {
                label: "test-image".into(),
                size: bytes.len() as u64,
                gpt: false,
            },
            &AtomicBool::new(false),
            &QuietReporter,
        );
        drop(device);
        drop(image);
        (result, image_path, device_path)
    }

    #[test]
    fn dd_read_back_verification_accepts_exact_data() {
        let (result, image, device) = flash_test_image(false);
        assert!(result.is_ok(), "{result:?}");
        fs::remove_file(image).unwrap();
        fs::remove_file(device).unwrap();
    }

    #[test]
    fn dd_read_back_verification_detects_successful_but_corrupted_write() {
        let (result, image, device) = flash_test_image(true);
        assert!(matches!(
            result,
            Err(ref message) if message == "USB drive verification failed. Read-back data does not match the ISO."
        ));
        fs::remove_file(image).unwrap();
        fs::remove_file(device).unwrap();
    }

    #[test]
    fn clears_last_mib_when_image_ends_before_it() {
        let blocks = 10_000;
        let block_size = 512;
        let image_size = (blocks - 4_096) * block_size;
        assert_eq!(
            trailing_clear_range(blocks, block_size, image_size),
            (blocks - 2_048, 2_048)
        );
    }

    #[test]
    fn clears_only_unused_tail_when_image_overlaps_last_mib() {
        let blocks = 10_000;
        let block_size = 512;
        let image_size = (blocks - 10) * block_size;
        assert_eq!(
            trailing_clear_range(blocks, block_size, image_size),
            (blocks - 10, 10)
        );
    }

    #[test]
    fn leaves_no_tail_when_image_fills_device() {
        let blocks = 10_000;
        let block_size = 512;
        let image_size = blocks * block_size;
        assert_eq!(
            trailing_clear_range(blocks, block_size, image_size),
            (blocks, 0)
        );
    }
}

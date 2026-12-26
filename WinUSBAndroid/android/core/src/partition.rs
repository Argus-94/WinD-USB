// Hybrid Legacy BIOS + UEFI partitioning for Windows installer media.
//
// One active FAT32 partition is written as MBR type 0xEF: Legacy BIOS uses
// the active flag and Windows boot code; UEFI recognizes 0xEF as an EFI System
// Partition and loads EFI/BOOT/BOOT{arch}.EFI. The partition starts at 1 MiB.

use std::io;

use crate::block::BlockDevice;
use crate::util::random_bytes;

const START_LBA: u64 = 2048; // 1 MiB at the required 512-byte logical sector size
const WIPE_BYTES: u64 = 1 << 20;
const MBR_SIZE: usize = 512;
const PARTITION_ENTRY: usize = 446;
const UEFI_SYSTEM_PARTITION_MBR_TYPE: u8 = 0xEF;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Partition {
    pub first_lba: u64,
    pub block_count: u64,
}

/// Where the single MBR/ESP partition goes on a disk of `n` 512-byte blocks.
pub fn layout(bs: u32, n: u64) -> io::Result<Partition> {
    if bs != 512 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Windows USB boot media requires 512-byte logical sectors",
        ));
    }
    if n <= START_LBA + 65_525 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "USB drive is too small",
        ));
    }
    // MBR stores both partition start and length in 32-bit LBA fields.
    if n - 1 > u32::MAX as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "MBR cannot address USB drives larger than 2 TiB",
        ));
    }
    Ok(Partition {
        first_lba: START_LBA,
        block_count: n - START_LBA,
    })
}

fn windows_mbr_boot_code() -> io::Result<Vec<u8>> {
    // mkmsbr relocates the MBR from 0000:7C00 to 0000:0600 before using its
    // embedded DAP. The published blob still points at 0000:7C91, so BIOS
    // writes the EDD read count over the PBR's call instruction at 0000:7C93.
    // The relocated DAP lives at 0000:0691.
    const DAP_POINTER_INSTRUCTION: usize = 0x37;
    const ORIGINAL: [u8; 3] = [0xBE, 0x91, 0x7C];
    const RELOCATED_DAP: u16 = 0x0600 + 0x0091;

    let mut boot_code = mkmsbr::MBR_WIN7_BOOT.to_vec();
    if boot_code.get(DAP_POINTER_INSTRUCTION..DAP_POINTER_INSTRUCTION + 3) != Some(&ORIGINAL) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected mkmsbr Win7 MBR DAP pointer encoding",
        ));
    }
    boot_code[DAP_POINTER_INSTRUCTION + 1..DAP_POINTER_INSTRUCTION + 3]
        .copy_from_slice(&RELOCATED_DAP.to_le_bytes());
    Ok(boot_code)
}

/// Wipe stale MBR/GPT signatures and create one active FAT32 ESP partition.
/// The boot code is the Windows 7+ BOOTMGR-compatible implementation from
/// `mkmsbr`; FAT32's matching multi-sector BOOTMGR code is installed by format.
pub fn wipe_and_partition(dev: &mut dyn BlockDevice) -> io::Result<Partition> {
    let n = dev.block_count();
    let part = layout(dev.block_size(), n)?;
    let wipe = (WIPE_BYTES / dev.block_size() as u64).min(n / 2);
    dev.zero_blocks(0, wipe)?;
    dev.zero_blocks(n - wipe, wipe)?;

    let mut mbr = [0u8; MBR_SIZE];
    let mut signature = random_bytes::<4>();
    if signature == [0; 4] {
        signature[0] = 1;
    }
    mbr[0x1B8..0x1BC].copy_from_slice(&signature);

    // Active MBR partition, type 0xEF so both legacy boot code and UEFI
    // firmware can recognize the same FAT32 partition as bootable media.
    let entry = PARTITION_ENTRY;
    mbr[entry] = 0x80;
    mbr[entry + 1..entry + 4].copy_from_slice(&[0xFE, 0xFF, 0xFF]);
    mbr[entry + 4] = UEFI_SYSTEM_PARTITION_MBR_TYPE;
    mbr[entry + 5..entry + 8].copy_from_slice(&[0xFE, 0xFF, 0xFF]);
    mbr[entry + 8..entry + 12].copy_from_slice(&(part.first_lba as u32).to_le_bytes());
    mbr[entry + 12..entry + 16].copy_from_slice(&(part.block_count as u32).to_le_bytes());
    mbr[510] = 0x55;
    mbr[511] = 0xAA;

    let boot_code = windows_mbr_boot_code()?;
    let mbr = mkmsbr::splice_mbr(&mbr, &boot_code)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    dev.write_blocks(0, &mbr)?;
    Ok(part)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::FileDevice;

    #[test]
    fn layout_is_aligned_and_mbr_addressable() {
        let p = layout(512, 64 * 1024 * 1024 / 512).unwrap();
        assert_eq!(p.first_lba, 2048);
        assert_eq!(p.first_lba + p.block_count, 64 * 1024 * 1024 / 512);
    }

    #[test]
    fn layout_rejects_unsupported_sector_size_and_over_2_tib() {
        assert!(layout(4096, 64 * 1024 * 1024 / 4096).is_err());
        assert!(layout(512, u32::MAX as u64 + 2).is_err());
    }

    #[test]
    fn writes_active_mbr_esp_and_windows_boot_code() {
        let path = std::env::temp_dir().join(format!("windusb-mbr-{}.img", std::process::id()));
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        f.set_len(64 << 20).unwrap();
        let mut dev = FileDevice::new(f, 512).unwrap();
        let p = wipe_and_partition(&mut dev).unwrap();

        let mut mbr = [0u8; 512];
        dev.read_blocks(0, &mut mbr).unwrap();
        let expected_boot_code = windows_mbr_boot_code().unwrap();
        assert_eq!(&mbr[0..440], &expected_boot_code[0..440]);
        assert_eq!(
            &mbr[0x37..0x3A],
            &[0xBE, 0x91, 0x06],
            "DAP targets relocated MBR"
        );
        assert_ne!(&mbr[0x1B8..0x1BC], &[0; 4], "Windows disk signature");
        assert_eq!(mbr[PARTITION_ENTRY], 0x80, "partition is active for BIOS");
        assert_eq!(
            mbr[PARTITION_ENTRY + 4],
            UEFI_SYSTEM_PARTITION_MBR_TYPE,
            "ESP type for UEFI"
        );
        assert_eq!(
            u32::from_le_bytes(
                mbr[PARTITION_ENTRY + 8..PARTITION_ENTRY + 12]
                    .try_into()
                    .unwrap()
            ),
            p.first_lba as u32
        );
        assert_eq!(
            u32::from_le_bytes(
                mbr[PARTITION_ENTRY + 12..PARTITION_ENTRY + 16]
                    .try_into()
                    .unwrap()
            ),
            p.block_count as u32
        );
        assert_eq!(&mbr[510..512], &[0x55, 0xAA]);

        let mut lba1 = [0u8; 512];
        dev.read_blocks(1, &mut lba1).unwrap();
        assert_ne!(&lba1[0..8], b"EFI PART", "stale GPT signature cleared");
        std::fs::remove_file(path).ok();
    }
}

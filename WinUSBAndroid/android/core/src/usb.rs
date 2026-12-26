// USB Mass Storage (Bulk-Only Transport + SCSI) driven from userspace.
//
// This is what makes the app work without root: Android never lets an app
// open /dev/block/sdX, but after the user grants USB permission it hands us
// the usbfs file descriptor of the device (UsbDeviceConnection
// .getFileDescriptor()). On that fd we send bulk and control transfers with
// the same usbdevfs ioctls libusb uses, and speak SCSI to the stick ourselves.

use std::io;
use std::os::fd::RawFd;

use crate::block::{check_range, BlockDevice};

// ── usbdevfs ioctls (linux/usbdevice_fs.h) ──

#[repr(C)]
struct BulkTransfer {
    ep: libc::c_uint,
    len: libc::c_uint,
    timeout: libc::c_uint, // ms
    data: *mut libc::c_void,
}

#[repr(C)]
struct CtrlTransfer {
    request_type: u8,
    request: u8,
    value: u16,
    index: u16,
    length: u16,
    timeout: u32, // ms
    data: *mut libc::c_void,
}

const fn ioc(dir: u64, nr: u64, size: usize) -> u64 {
    (dir << 30) | ((size as u64) << 16) | ((b'U' as u64) << 8) | nr
}
const IOC_WRITE: u64 = 1;
const IOC_READ: u64 = 2;
const USBDEVFS_CONTROL: u64 = ioc(IOC_READ | IOC_WRITE, 0, std::mem::size_of::<CtrlTransfer>());
const USBDEVFS_BULK: u64 = ioc(IOC_READ | IOC_WRITE, 2, std::mem::size_of::<BulkTransfer>());
const USBDEVFS_CLEAR_HALT: u64 = ioc(IOC_READ, 21, std::mem::size_of::<libc::c_uint>());
const USBDEVFS_RESET: u64 = ioc(0, 20, 0);
const USBDEVFS_CLAIMINTERFACE: u64 = ioc(IOC_READ, 15, std::mem::size_of::<libc::c_uint>());

const BULK_TIMEOUT_MS: u32 = 20_000;
/// Bytes per bulk ioctl. usbfs limits a single URB buffer to 16 MiB by default; stay well under.
const MAX_URB: usize = 256 << 10;
/// Smallest piece tried when the kernel can't allocate a transfer buffer.
const MIN_URB: usize = 4 << 10;
/// Bytes per SCSI READ/WRITE command (Linux usb-storage uses 120 KiB; 128 KiB is widely safe).
const MAX_CMD_BYTES: u32 = 128 << 10;

fn ioctl(fd: RawFd, req: u64, arg: *mut libc::c_void) -> io::Result<i32> {
    let r = unsafe { libc::ioctl(fd, req as _, arg) };
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(r)
    }
}

/// A claimed USB mass-storage interface. The fd belongs to the Java
/// UsbDeviceConnection, which also claimed the interface; we never close it.
pub struct UsbMassStorage {
    fd: RawFd,
    ep_in: u8,
    ep_out: u8,
    interface: u16,
    tag: u32,
    block_size: u32,
    blocks: u64,
    pub vendor: String,
    pub product: String,
}

/// INQUIRY strings are space (sometimes NUL) padded ASCII: clean them up.
fn scsi_text(b: &[u8]) -> String {
    let s: String = b
        .iter()
        .map(|&c| if c.is_ascii_graphic() { c as char } else { ' ' })
        .collect();
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Dir {
    In,
    Out,
    None,
}

fn usb_err(msg: impl Into<String>) -> io::Error {
    io::Error::other(msg.into())
}

fn parse_sense_response(status: u8, data: &[u8]) -> io::Result<(u8, u8, u8)> {
    if status != 0 {
        return Err(usb_err("REQUEST SENSE returned failure status"));
    }
    let response = data
        .first()
        .map(|byte| byte & 0x7F)
        .ok_or_else(|| usb_err("empty REQUEST SENSE response"))?;
    match response {
        0x70 | 0x71 if data.len() >= 14 && data[7] >= 6 => Ok((data[2] & 0x0F, data[12], data[13])),
        0x72 | 0x73 if data.len() >= 8 => Ok((data[1] & 0x0F, data[2], data[3])),
        0x70..=0x73 => Err(usb_err("short REQUEST SENSE response")),
        _ => Err(usb_err(format!(
            "unsupported REQUEST SENSE response format {response:#04x}"
        ))),
    }
}

impl UsbMassStorage {
    pub fn open(fd: RawFd, interface: u16, ep_in: u8, ep_out: u8) -> io::Result<Self> {
        let mut dev = UsbMassStorage {
            fd,
            ep_in: ep_in | 0x80,
            ep_out: ep_out & 0x7F,
            interface,
            tag: 1,
            block_size: 512,
            blocks: 0,
            vendor: String::new(),
            product: String::new(),
        };

        // INQUIRY: vendor and product strings.
        let mut inq = [0u8; 36];
        dev.command(&[0x12, 0, 0, 0, 36, 0], Dir::In, &mut inq)?;
        dev.vendor = scsi_text(&inq[8..16]);
        dev.product = scsi_text(&inq[16..32]);

        // Wait for the medium (card readers and slow sticks take a moment).
        let mut ready = false;
        for _ in 0..30 {
            if dev.command(&[0, 0, 0, 0, 0, 0], Dir::None, &mut []).is_ok() {
                ready = true;
                break;
            }
            let _ = dev.request_sense();
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        if !ready {
            return Err(usb_err("USB drive is not ready (no medium?)"));
        }

        // READ CAPACITY (10), then (16) for drives over 2 TiB.
        let mut cap = [0u8; 8];
        dev.command(&[0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0], Dir::In, &mut cap)?;
        let last = u32::from_be_bytes(cap[0..4].try_into().unwrap());
        let mut bs = u32::from_be_bytes(cap[4..8].try_into().unwrap());
        let mut blocks = last as u64 + 1;
        if last == u32::MAX {
            let mut cap16 = [0u8; 32];
            let mut cdb = [0u8; 16];
            cdb[0] = 0x9E;
            cdb[1] = 0x10;
            cdb[13] = 32;
            dev.command(&cdb, Dir::In, &mut cap16)?;
            blocks = u64::from_be_bytes(cap16[0..8].try_into().unwrap()) + 1;
            bs = u32::from_be_bytes(cap16[8..12].try_into().unwrap());
        }
        if !matches!(bs, 512 | 1024 | 2048 | 4096) {
            return Err(usb_err(format!("unsupported block size {}", bs)));
        }
        dev.block_size = bs;
        dev.blocks = blocks;
        Ok(dev)
    }

    fn bulk(&self, ep: u8, buf: &mut [u8]) -> io::Result<usize> {
        let mut t = BulkTransfer {
            ep: ep as libc::c_uint,
            len: buf.len() as libc::c_uint,
            timeout: BULK_TIMEOUT_MS,
            data: buf.as_mut_ptr() as *mut libc::c_void,
        };
        ioctl(
            self.fd,
            USBDEVFS_BULK,
            &mut t as *mut _ as *mut libc::c_void,
        )
        .map(|n| n as usize)
    }

    /// Transfer the whole buffer, in URB-sized pieces. Returns bytes moved
    /// (short only if the device ended the transfer early).
    ///
    /// usbfs copies each piece into a kernel buffer of that size. When memory is
    /// fragmented (a phone streaming gigabytes through the page cache) that
    /// allocation can fail with ENOMEM before anything is sent: the device is
    /// still waiting for the same data, so retry it in smaller pieces.
    fn bulk_all(&self, ep: u8, buf: &mut [u8]) -> io::Result<usize> {
        let mut done = 0;
        let mut urb = MAX_URB;
        let mut nomem = 0;
        while done < buf.len() {
            let end = (done + urb).min(buf.len());
            let n = match self.bulk(ep, &mut buf[done..end]) {
                Ok(n) => n,
                Err(e) if e.raw_os_error() == Some(libc::ENOMEM) && nomem < 40 => {
                    nomem += 1;
                    if urb > MIN_URB {
                        urb /= 2;
                    }
                    crate::log(
                        "usb",
                        &format!(
                            "no kernel memory for the transfer, retrying with {} KiB",
                            urb >> 10
                        ),
                    );
                    std::thread::sleep(std::time::Duration::from_millis(if urb == MIN_URB {
                        250
                    } else {
                        20
                    }));
                    continue;
                }
                Err(e) => return Err(e),
            };
            done += n;
            if n < end - (done - n) {
                break; // short packet
            }
        }
        Ok(done)
    }

    /// Last resort when the device stops answering: reset the USB port (the
    /// device re-initialises, keeping its address), re-claim the interface and
    /// wait for it to be ready again.
    fn port_reset(&mut self) {
        crate::log("usb", "resetting the USB port");
        let _ = ioctl(self.fd, USBDEVFS_RESET, std::ptr::null_mut());
        std::thread::sleep(std::time::Duration::from_millis(500));
        let mut iface = self.interface as libc::c_uint;
        let _ = ioctl(
            self.fd,
            USBDEVFS_CLAIMINTERFACE,
            &mut iface as *mut _ as *mut libc::c_void,
        );
        self.clear_halt(self.ep_in);
        self.clear_halt(self.ep_out);
        for _ in 0..25 {
            if self
                .command(&[0, 0, 0, 0, 0, 0], Dir::None, &mut [])
                .is_ok()
            {
                return;
            }
            let _ = self.request_sense();
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    }

    fn clear_halt(&self, ep: u8) {
        let mut e = ep as libc::c_uint;
        let _ = ioctl(
            self.fd,
            USBDEVFS_CLEAR_HALT,
            &mut e as *mut _ as *mut libc::c_void,
        );
    }

    /// Bulk-Only Mass Storage Reset plus clearing both endpoints (BOT spec 5.3.4).
    fn reset_recovery(&self) {
        let mut ctrl = CtrlTransfer {
            request_type: 0x21, // class, interface, host-to-device
            request: 0xFF,
            value: 0,
            index: self.interface,
            length: 0,
            timeout: 5000,
            data: std::ptr::null_mut(),
        };
        let _ = ioctl(
            self.fd,
            USBDEVFS_CONTROL,
            &mut ctrl as *mut _ as *mut libc::c_void,
        );
        self.clear_halt(self.ep_in);
        self.clear_halt(self.ep_out);
    }

    fn request_sense(&mut self) -> io::Result<(u8, u8, u8)> {
        let mut s = [0u8; 18];
        let status = self.transport(&[0x03, 0, 0, 0, 18, 0], Dir::In, &mut s)?;
        parse_sense_response(status, &s)
    }

    /// Run one SCSI command; a CHECK CONDITION becomes an error with sense data.
    fn command(&mut self, cdb: &[u8], dir: Dir, data: &mut [u8]) -> io::Result<()> {
        match self.transport(cdb, dir, data)? {
            0 => Ok(()),
            _ => {
                let (key, asc, ascq) = self.request_sense()?;
                Err(usb_err(format!(
                    "SCSI command {:#04x} failed (sense {:x}/{:02x}/{:02x})",
                    cdb[0], key, asc, ascq
                )))
            }
        }
    }

    /// CBW -> data -> CSW. Returns the CSW status (0 ok, 1 failed).
    fn transport(&mut self, cdb: &[u8], dir: Dir, data: &mut [u8]) -> io::Result<u8> {
        let tag = self.tag;
        self.tag = self.tag.wrapping_add(1);

        let mut cbw = [0u8; 31];
        cbw[0..4].copy_from_slice(&0x4342_5355u32.to_le_bytes());
        cbw[4..8].copy_from_slice(&tag.to_le_bytes());
        cbw[8..12].copy_from_slice(&(data.len() as u32).to_le_bytes());
        cbw[12] = if dir == Dir::In { 0x80 } else { 0 };
        cbw[13] = 0; // LUN 0
        cbw[14] = cdb.len() as u8;
        cbw[15..15 + cdb.len()].copy_from_slice(cdb);
        match self.bulk(self.ep_out, &mut cbw) {
            Ok(31) => {}
            Ok(_) => {
                self.reset_recovery();
                return Err(usb_err("short CBW"));
            }
            Err(e) => {
                self.reset_recovery();
                return Err(e);
            }
        }

        let mut transferred = Some(0usize);
        if !data.is_empty() {
            let ep = if dir == Dir::In {
                self.ep_in
            } else {
                self.ep_out
            };
            match self.bulk_all(ep, data) {
                Ok(n) => transferred = Some(n),
                Err(e) if e.raw_os_error() == Some(libc::EPIPE) => {
                    self.clear_halt(ep); // stalled: the CSW still follows
                    transferred = None;
                }
                Err(e) => {
                    self.reset_recovery();
                    return Err(e);
                }
            }
        }

        let mut csw = [0u8; 13];
        let mut got = self.bulk(self.ep_in, &mut csw);
        if matches!(&got, Err(e) if e.raw_os_error() == Some(libc::EPIPE)) {
            self.clear_halt(self.ep_in);
            got = self.bulk(self.ep_in, &mut csw);
        }
        match got {
            Ok(13) => {}
            Ok(_) | Err(_) => {
                self.reset_recovery();
                return Err(got.err().unwrap_or_else(|| usb_err("short CSW")));
            }
        }
        if u32::from_le_bytes(csw[0..4].try_into().unwrap()) != 0x5342_5355
            || u32::from_le_bytes(csw[4..8].try_into().unwrap()) != tag
        {
            self.reset_recovery();
            return Err(usb_err("invalid CSW"));
        }
        let status = csw[12];
        match status {
            0 | 1 => {}
            _ => {
                self.reset_recovery();
                return Err(usb_err("USB phase error"));
            }
        }
        if status == 0 {
            let Some(transferred) = transferred else {
                self.reset_recovery();
                return Err(usb_err("USB data phase stalled but CSW reported success"));
            };
            let residue = u32::from_le_bytes(csw[8..12].try_into().unwrap());
            if let Err(e) = Self::validate_data_phase(cdb, dir, data, transferred, residue) {
                self.reset_recovery();
                return Err(e);
            }
        }
        Ok(status)
    }

    fn validate_data_phase(
        cdb: &[u8],
        dir: Dir,
        data: &[u8],
        transferred: usize,
        residue: u32,
    ) -> io::Result<()> {
        let requested = data.len();
        let requested_u64 = requested as u64;
        let transferred_u64 = transferred as u64;
        let residue_u64 = u64::from(residue);
        if transferred_u64 > requested_u64
            || residue_u64 > requested_u64
            || transferred_u64 + residue_u64 != requested_u64
        {
            return Err(usb_err(format!(
                "inconsistent USB data phase: requested {requested} bytes, received {transferred}, CSW residue {residue}"
            )));
        }

        // INQUIRY needs 32 bytes for the fields this app reads. Fixed-format
        // REQUEST SENSE needs 14 bytes; descriptor-format sense needs 4. Block
        // I/O and all other commands must transfer the complete buffer.
        let minimum = match (cdb.first().copied(), dir) {
            (Some(0x12), Dir::In) => requested.min(32),
            (Some(0x03), Dir::In) => match data.first().map(|byte| byte & 0x7F) {
                Some(0x70) | Some(0x71) => requested.min(14),
                Some(0x72) | Some(0x73) => requested.min(8),
                _ => requested,
            },
            _ => requested,
        };
        if transferred < minimum {
            return Err(usb_err(format!(
                "short SCSI data response: expected at least {minimum} bytes, received {transferred}"
            )));
        }
        Ok(())
    }

    fn rw_cdb(&self, write: bool, lba: u64, count: u32) -> Vec<u8> {
        if lba + count as u64 <= u32::MAX as u64 && count <= u16::MAX as u32 {
            let mut c = vec![if write { 0x2A } else { 0x28 }, 0, 0, 0, 0, 0, 0, 0, 0, 0];
            c[2..6].copy_from_slice(&(lba as u32).to_be_bytes());
            c[7..9].copy_from_slice(&(count as u16).to_be_bytes());
            c
        } else {
            let mut c = vec![0u8; 16];
            c[0] = if write { 0x8A } else { 0x88 };
            c[2..10].copy_from_slice(&lba.to_be_bytes());
            c[10..14].copy_from_slice(&count.to_be_bytes());
            c
        }
    }

    fn blocks_per_cmd(&self) -> u64 {
        (MAX_CMD_BYTES / self.block_size).max(1) as u64
    }
}

impl BlockDevice for UsbMassStorage {
    fn block_size(&self) -> u32 {
        self.block_size
    }
    fn block_count(&self) -> u64 {
        self.blocks
    }

    fn read_blocks(&mut self, lba: u64, buf: &mut [u8]) -> io::Result<()> {
        check_range(lba, buf.len(), self.block_size, self.blocks)?;
        let bs = self.block_size as usize;
        let per = self.blocks_per_cmd();
        let mut done = 0u64;
        let total = (buf.len() / bs) as u64;
        while done < total {
            let n = per.min(total - done);
            let cdb = self.rw_cdb(false, lba + done, n as u32);
            let slice = &mut buf[(done as usize * bs)..((done + n) as usize * bs)];
            self.command(&cdb, Dir::In, slice)?;
            done += n;
        }
        Ok(())
    }

    fn write_blocks(&mut self, lba: u64, buf: &[u8]) -> io::Result<()> {
        check_range(lba, buf.len(), self.block_size, self.blocks)?;
        let bs = self.block_size as usize;
        let per = self.blocks_per_cmd();
        let mut done = 0u64;
        let total = (buf.len() / bs) as u64;
        // usbdevfs wants a mutable buffer even for OUT transfers.
        let mut tmp = vec![0u8; (per as usize) * bs];
        while done < total {
            let n = per.min(total - done);
            let len = n as usize * bs;
            tmp[..len].copy_from_slice(&buf[(done as usize * bs)..(done as usize * bs + len)]);
            let cdb = self.rw_cdb(true, lba + done, n as u32);
            let mut attempt = 0;
            loop {
                match self.command(&cdb, Dir::Out, &mut tmp[..len]) {
                    Ok(()) => break,
                    Err(e) if attempt < 3 && e.raw_os_error() != Some(libc::ENODEV) => {
                        attempt += 1;
                        crate::log(
                            "usb",
                            &format!("write at {} failed ({}), retrying", lba + done, e),
                        );
                        std::thread::sleep(std::time::Duration::from_millis(300));
                        // A timeout means the device is stuck; the BOT reset (done
                        // already) doesn't always free it, a port reset does.
                        if attempt >= 2 || e.kind() == io::ErrorKind::TimedOut {
                            self.port_reset();
                        }
                    }
                    Err(e) => return Err(e),
                }
            }
            done += n;
        }
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        // SYNCHRONIZE CACHE (10). Many sticks don't implement it; that's fine,
        // but don't hide a disconnect or another real device error.
        let cdb = [0x35, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        match self.transport(&cdb, Dir::None, &mut [])? {
            0 => Ok(()),
            1 => {
                let (key, asc, ascq) = self.request_sense()?;
                if key == 0x05 && asc == 0x20 && ascq == 0x00 {
                    Ok(()) // ILLEGAL REQUEST: command not supported
                } else {
                    Err(usb_err(format!(
                        "SYNCHRONIZE CACHE failed (sense {:x}/{:02x}/{:02x})",
                        key, asc, ascq
                    )))
                }
            }
            _ => Err(usb_err("invalid SYNCHRONIZE CACHE status")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_sense_response, Dir, UsbMassStorage};

    #[test]
    fn block_io_requires_full_data_phase_and_matching_residue() {
        let read10 = [0x28, 0, 0, 0, 0, 0, 0, 0, 1, 0];
        let data = [0u8; 512];
        assert!(UsbMassStorage::validate_data_phase(&read10, Dir::In, &data, 512, 0).is_ok());
        assert!(UsbMassStorage::validate_data_phase(&read10, Dir::In, &data, 256, 256).is_err());
        assert!(UsbMassStorage::validate_data_phase(&read10, Dir::In, &data, 512, 1).is_err());
    }

    #[test]
    fn only_sufficient_inquiry_and_sense_responses_may_be_short() {
        let inquiry = [0x12, 0, 0, 0, 36, 0];
        let inquiry_data = [0u8; 36];
        assert!(
            UsbMassStorage::validate_data_phase(&inquiry, Dir::In, &inquiry_data, 32, 4).is_ok()
        );
        assert!(
            UsbMassStorage::validate_data_phase(&inquiry, Dir::In, &inquiry_data, 31, 5).is_err()
        );

        let request_sense = [0x03, 0, 0, 0, 18, 0];
        let mut fixed_sense = [0u8; 18];
        fixed_sense[0] = 0x70;
        assert!(
            UsbMassStorage::validate_data_phase(&request_sense, Dir::In, &fixed_sense, 14, 4)
                .is_ok()
        );
        assert!(
            UsbMassStorage::validate_data_phase(&request_sense, Dir::In, &fixed_sense, 13, 5)
                .is_err()
        );

        let mut descriptor_sense = [0u8; 18];
        descriptor_sense[0] = 0x72;
        assert!(UsbMassStorage::validate_data_phase(
            &request_sense,
            Dir::In,
            &descriptor_sense,
            4,
            14
        )
        .is_err());
        assert!(UsbMassStorage::validate_data_phase(
            &request_sense,
            Dir::In,
            &descriptor_sense,
            7,
            11
        )
        .is_err());
        assert!(UsbMassStorage::validate_data_phase(
            &request_sense,
            Dir::In,
            &descriptor_sense,
            8,
            10
        )
        .is_ok());
    }

    #[test]
    fn no_data_command_requires_zero_residue() {
        assert!(UsbMassStorage::validate_data_phase(&[0x35], Dir::None, &[], 0, 0).is_ok());
        assert!(UsbMassStorage::validate_data_phase(&[0x35], Dir::None, &[], 0, 1).is_err());
    }

    #[test]
    fn parses_fixed_and_descriptor_sense_and_rejects_failed_or_unknown_responses() {
        let mut fixed = [0u8; 18];
        fixed[0] = 0xF0; // fixed-format response 0x70 plus VALID bit
        fixed[2] = 0x05;
        fixed[7] = 10;
        fixed[12] = 0x20;
        assert_eq!(parse_sense_response(0, &fixed).unwrap(), (0x05, 0x20, 0));

        let mut descriptor = [0u8; 8];
        descriptor[0] = 0xF2; // descriptor-format response 0x72 plus VALID bit
        descriptor[1] = 0x05;
        descriptor[2] = 0x20;
        assert_eq!(
            parse_sense_response(0, &descriptor).unwrap(),
            (0x05, 0x20, 0)
        );
        assert!(parse_sense_response(1, &descriptor).is_err());
        assert!(parse_sense_response(0, &[0x70; 13]).is_err());
        let mut malformed_fixed = fixed;
        malformed_fixed[7] = 5;
        assert!(parse_sense_response(0, &malformed_fixed).is_err());
        assert!(parse_sense_response(0, &[0x72; 7]).is_err());
        assert!(parse_sense_response(0, &[0x7F; 18]).is_err());
    }
}

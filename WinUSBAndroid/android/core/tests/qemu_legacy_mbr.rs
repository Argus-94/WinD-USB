use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windusb::block::{BlockDevice, FileDevice};
use windusb::partition::wipe_and_partition;

const IMAGE_BYTES: u64 = 64 * 1024 * 1024;
const MARKER: &str = "MKMSBR MBR OK";

/// Boots the actual MBR produced by the app, not mkmsbr's unpatched helper.
/// Requires `nasm`, `make`, and `qemu-system-i386`; run with:
/// `cargo test --test qemu_legacy_mbr -- --ignored --nocapture`.
#[test]
#[ignore = "requires NASM and QEMU"]
fn app_win7_mbr_chains_to_active_partition_and_reaches_pbr_marker() {
    for tool in ["nasm", "make", "qemu-system-i386"] {
        assert!(
            Command::new("which")
                .arg(tool)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success()),
            "required QEMU test tool is missing: {tool}"
        );
    }

    let boot_asm = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../vendor/mkmsbr/boot-asm");
    build_test_fixtures(&boot_asm);
    let fake_pbr = fs::read(boot_asm.join("build/fake_pbr.bin")).expect("read fake PBR fixture");
    assert_eq!(fake_pbr.len(), 512, "PBR fixture must be one sector");

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let temp = std::env::temp_dir().join(format!(
        "windusb-app-mbr-qemu-{}-{nonce}",
        std::process::id()
    ));
    fs::create_dir(&temp).expect("create isolated QEMU test directory");
    let image = temp.join("app-mbr.img");
    let serial = temp.join("serial.log");

    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&image)
        .expect("create virtual disk file");
    file.set_len(IMAGE_BYTES).expect("size virtual disk");
    let mut disk = FileDevice::new(file, 512).expect("open file-backed disk");
    let partition = wipe_and_partition(&mut disk).expect("write app MBR and partition table");
    disk.write_blocks(partition.first_lba, &fake_pbr)
        .expect("write marker PBR to the active partition");
    disk.flush().expect("flush virtual disk");
    drop(disk);

    let drive = format!("file={},format=raw,if=ide", image.display());
    let mut qemu = Command::new("qemu-system-i386")
        .args([
            "-drive",
            &drive,
            "-boot",
            "c",
            "-serial",
            &format!("file:{}", serial.display()),
            "-monitor",
            "none",
            "-display",
            "none",
            "-no-reboot",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start QEMU SeaBIOS");

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut reached_marker = false;
    while Instant::now() < deadline {
        if fs::read_to_string(&serial).is_ok_and(|output| output.contains(MARKER)) {
            reached_marker = true;
            break;
        }
        if qemu.try_wait().expect("poll QEMU").is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let _ = qemu.kill();
    let _ = qemu.wait();
    let output = fs::read_to_string(&serial).unwrap_or_default();
    let _ = fs::remove_dir_all(&temp);

    assert!(
        reached_marker || output.contains(MARKER),
        "SeaBIOS did not reach the PBR marker; serial output: {output:?}"
    );
}

fn build_test_fixtures(boot_asm: &Path) {
    let status = Command::new("make")
        .arg("test-fixtures")
        .current_dir(boot_asm)
        .status()
        .expect("run NASM fixture build");
    assert!(status.success(), "building QEMU PBR fixture failed");
}

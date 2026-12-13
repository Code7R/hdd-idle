use anyhow::{Context, Result};
use glob::Pattern;
use log::{LevelFilter, debug, error, warn};
use simple_logger::SimpleLogger;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;
use winnow_args::{Args, report};

/// Suspend Linux disks when their I/O counters remain unchanged.
#[derive(Args, Debug)]
#[arg(name = "hdd-idle", version)]
struct Cli {
    /// Check interval in seconds
    #[arg(short, default = "120")]
    interval: u32,
    /// Force suspend after N cycles (positive value or zero to disable)
    #[arg(short, default = "5")]
    force_cycles: u32,
    /// Wildcard used to select affected drives
    #[arg(short, long = "dev-pattern", default = "/dev/sd?")]
    dev_pattern: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PowerMode {
    Active,
    StandbyOrSleeping,
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct DiskStats {
    reads_completed: u64,
    writes_completed: u64,
}

fn main() -> Result<()> {
    SimpleLogger::new()
        .with_level(LevelFilter::Info)
        .env()
        .init()
        .unwrap();
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let cli = match Cli::parse_from(&args) {
        Ok(cli) => cli,
        Err(err) => std::process::exit(report(&err, "hdd-idle")),
    };
    run(cli)
}

fn run(cli: Cli) -> Result<()> {
    let pattern = Pattern::new(&cli.dev_pattern)
        .with_context(|| format!("invalid device wildcard: {}", cli.dev_pattern))?;
    let interval = Duration::from_secs(cli.interval as u64);
    let force_cycles = cli.force_cycles as u64;
    let mut previous: HashMap<PathBuf, DiskStats> = HashMap::new();
    // This counter is provided by kernels with suspend statistics enabled.
    // Keep the last value so a change reveals a suspend/resume between cycles.
    let mut previous_suspend_count = read_suspend_success_count().ok();
    let mut cycle: u64 = 0;

    debug!(
        "starting: interval={}s, force_cycles={}, device_pattern={}",
        cli.interval, cli.force_cycles, cli.dev_pattern
    );

    loop {
        thread::sleep(interval);
        cycle = cycle.wrapping_add(1);
        let force = (force_cycles > 0) && cycle.is_multiple_of(force_cycles);

        let suspend_count = match read_suspend_success_count() {
            Ok(count) => Some(count),
            Err(err) => {
                debug!("cannot read sysfs suspend counter: {err}");
                None
            }
        };
        let resumed = match (previous_suspend_count, suspend_count) {
            (Some(previous_count), Some(current_count)) => previous_count != current_count,
            _ => false,
        };
        if let Some(count) = suspend_count {
            previous_suspend_count = Some(count);
        }
        if resumed {
            debug!("system suspend/resume detected; discarding previous disk statistics and rechecking in the next cycle");
            previous.clear();
            continue;
        }

        let current = match read_diskstats(&pattern) {
            Ok(stats) => stats,
            Err(err) => {
                error!("cannot read /proc/diskstats: {err:#}");
                continue;
            }
        };

        let live_devices: HashSet<_> = current.keys().cloned().collect();
        previous.retain(|device, _| live_devices.contains(device));

        for (device, stats) in current {
            let unchanged = previous.get(&device).is_some_and(|old| old == &stats);
            previous.insert(device.clone(), stats);

            if force {
                debug!(
                    "forcing suspend after {force_cycles} cycles: {}",
                    device.display()
                );
                match open_device(&device) {
                    Ok(file) => suspend(&file, &device),
                    Err(err) => error!("cannot open {}: {err}", device.display()),
                }
            } else if unchanged {
                // Open only once. The same fd is used for CHECK POWER MODE and,
                // if needed, STANDBY IMMEDIATE.
                match open_device(&device) {
                    Ok(file) => match power_mode(&file, &device) {
                        PowerMode::StandbyOrSleeping => {
                            debug!("device is already suspended: {}", device.display());
                        }
                        PowerMode::Active => {
                            debug!("no I/O activity detected; suspending {}", device.display());
                            suspend(&file, &device);
                        }
                        PowerMode::Unknown => {
                            warn!(
                                "could not determine power mode for {}; attempting suspend",
                                device.display()
                            );
                            suspend(&file, &device);
                        }
                    },
                    Err(err) => error!("cannot open {}: {err}", device.display()),
                }
            } else {
                debug!(
                    "I/O activity detected or first observation: {}",
                    device.display()
                );
            }
        }
    }
}

/// Read the kernel's cumulative count of successful system suspend cycles.
fn read_suspend_success_count() -> Result<u64> {
    let path = "/sys/power/suspend_stats/success";
    let contents = fs::read_to_string(path)
        .with_context(|| format!("reading {path}"))?;
    contents
        .trim()
        .parse()
        .with_context(|| format!("parsing suspend counter from {path}"))
}

fn read_diskstats(pattern: &Pattern) -> Result<HashMap<PathBuf, DiskStats>> {
    let contents = fs::read_to_string("/proc/diskstats")?;
    let mut result = HashMap::new();

    for (line_no, line) in contents.lines().enumerate() {
        let fields: Vec<_> = line.split_whitespace().collect();
        if fields.len() < 8 {
            warn!("ignoring malformed /proc/diskstats line {}", line_no + 1);
            continue;
        }
        let device = PathBuf::from("/dev").join(fields[2]);
        if !pattern.matches_path(&device) {
            continue;
        }
        let reads_completed = match fields[3].parse() {
            Ok(value) => value,
            Err(err) => {
                warn!("invalid read counter for {}: {err}", device.display());
                continue;
            }
        };
        let writes_completed = match fields[7].parse() {
            Ok(value) => value,
            Err(err) => {
                warn!("invalid write counter for {}: {err}", device.display());
                continue;
            }
        };
        result.insert(
            device,
            DiskStats {
                reads_completed,
                writes_completed,
            },
        );
    }
    Ok(result)
}

// Linux SG_IO ioctl and ATA PASS-THROUGH(16) constants.
const SG_IO: libc::c_ulong = 0x2285;
const SG_DXFER_NONE: i32 = -1;
const ATA_PASS_THROUGH_16: u8 = 0x85;
const ATA_PROTOCOL_NON_DATA: u8 = 0x06;
const ATA_CHECK_POWER_MODE: u8 = 0xe5;
const ATA_CHECK_POWER_MODE_2: u8 = 0x98;
const ATA_STANDBY_IMMEDIATE: u8 = 0xe0;

// Layout of Linux's struct sg_io_hdr (include/scsi/sg.h).
#[repr(C)]
struct SgIoHdr {
    interface_id: i32,
    dxfer_direction: i32,
    cmd_len: u8,
    mx_sb_len: u8,
    iovec_count: u16,
    dxfer_len: u32,
    dxferp: *mut libc::c_void,
    cmdp: *mut u8,
    sbp: *mut u8,
    timeout: u32,
    flags: u32,
    pack_id: i32,
    usr_ptr: *mut libc::c_void,
    status: u8,
    masked_status: u8,
    msg_status: u8,
    sb_len_wr: u8,
    host_status: u16,
    driver_status: u16,
    resid: i32,
    duration: u32,
    info: u32,
}

fn open_device(device: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(device)
}

fn power_mode(file: &File, device: &Path) -> PowerMode {
    for command in [ATA_CHECK_POWER_MODE, ATA_CHECK_POWER_MODE_2] {
        match ata_pass_through(file, command) {
            Ok(result) => {
                return match result.sector_count {
                    Some(0xff) => PowerMode::Active,
                    Some(_) => PowerMode::StandbyOrSleeping,
                    None => {
                        debug!("SG_IO returned no ATA registers for {}", device.display());
                        PowerMode::Unknown
                    }
                };
            }
            Err(err) => debug!("ATA CHECK POWER MODE 0x{command:02x} failed for {}: {err}", device.display()),
        }
    }
    PowerMode::Unknown
}

struct AtaResult {
    sector_count: Option<u8>,
}

fn ata_pass_through(file: &File, ata_command: u8) -> std::io::Result<AtaResult> {
    let mut cdb = [0u8; 16];
    cdb[0] = ATA_PASS_THROUGH_16;
    cdb[1] = ATA_PROTOCOL_NON_DATA;
    cdb[2] = 0x20; // CK_COND: request ATA registers in sense data.
    cdb[13] = 0x40; // ATA device register.
    cdb[14] = ata_command;

    let mut sense = [0u8; 64];
    let mut hdr = SgIoHdr {
        interface_id: b'S' as i32,
        dxfer_direction: SG_DXFER_NONE,
        cmd_len: cdb.len() as u8,
        mx_sb_len: sense.len() as u8,
        iovec_count: 0,
        dxfer_len: 0,
        dxferp: std::ptr::null_mut(),
        cmdp: cdb.as_mut_ptr(),
        sbp: sense.as_mut_ptr(),
        timeout: 15_000,
        flags: 0,
        pack_id: 0,
        usr_ptr: std::ptr::null_mut(),
        status: 0,
        masked_status: 0,
        msg_status: 0,
        sb_len_wr: 0,
        host_status: 0,
        driver_status: 0,
        resid: 0,
        duration: 0,
        info: 0,
    };

    // SAFETY: hdr, CDB, and sense buffer remain valid and writable for ioctl.
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), SG_IO, &mut hdr) };
    if rc < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if hdr.host_status != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Other,
            format!("SG_IO host status {:#x}", hdr.host_status),
        ));
    }

    if hdr.status != 0 && !(hdr.status == 0x02 && (hdr.driver_status & 0x0f) == 0x08) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Other,
            format!("SG_IO status={:#x}, driver_status={:#x}", hdr.status, hdr.driver_status),
        ));
    }

    let sense_len = usize::from(hdr.sb_len_wr).min(sense.len());
    Ok(AtaResult {
        sector_count: ata_sector_count_from_sense(&sense[..sense_len]),
    })
}

/// Extract the ATA sector-count register from an ATA Return Descriptor (0x09).
fn ata_sector_count_from_sense(sense: &[u8]) -> Option<u8> {
    if sense.len() < 8 {
        return None;
    }
    let (mut offset, end) = match sense[0] & 0x7f {
        0x72 | 0x73 => (8usize, sense.len()),
        0x70 | 0x71 => (8usize, (8usize + usize::from(*sense.get(7)?)).min(sense.len())),
        _ => return None,
    };
    while offset + 2 <= end {
        let descriptor_type = sense[offset];
        let descriptor_len = usize::from(sense[offset + 1]);
        let next = offset + 2 + descriptor_len;
        if next > end {
            break;
        }
        if descriptor_type == 0x09 && descriptor_len >= 0x0c {
            // Descriptor offsets: 0 type, 1 length, 2 extend, 3 error,
            // 4-5 sector count (high/low); the low byte is at offset 5.
            return Some(sense[offset + 5]);
        }
        offset = next;
    }
    None
}

fn suspend(file: &File, device: &Path) {
    match ata_pass_through(file, ATA_STANDBY_IMMEDIATE) {
        Ok(_) => debug!("STANDBY IMMEDIATE submitted through SG_IO: {}", device.display()),
        Err(err) => error!("SG_IO STANDBY IMMEDIATE failed for {}: {err}", device.display()),
    }
}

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

const HDIO_DRIVE_CMD: libc::c_ulong = 0x031f;
const WIN_CHECKPOWERMODE1: u8 = 0xe5;
const WIN_CHECKPOWERMODE2: u8 = 0x98;
const WIN_STANDBYNOW1: u8 = 0xe0;
const WIN_STANDBYNOW2: u8 = 0x94;

fn open_device(device: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(device)
}

fn power_mode(file: &File, device: &Path) -> PowerMode {
    let mut args = [WIN_CHECKPOWERMODE1, 0, 0, 0];
    if drive_cmd(file.as_raw_fd(), &mut args).is_ok() {
        return decode_power_mode(&args);
    }

    args = [WIN_CHECKPOWERMODE2, 0, 0, 0];
    match drive_cmd(file.as_raw_fd(), &mut args) {
        Ok(()) => decode_power_mode(&args),
        Err(err) if err.raw_os_error() == Some(libc::EIO) && args[0] == 0 && args[1] == 0 => {
            PowerMode::StandbyOrSleeping
        }
        Err(err) => {
            debug!("power-mode ioctl failed for {}: {err}", device.display());
            PowerMode::Unknown
        }
    }
}

fn drive_cmd(fd: std::os::fd::RawFd, args: &mut [u8; 4]) -> std::io::Result<()> {
    // SAFETY: fd is an open block-device descriptor and args points to a writable
    // HDIO_DRIVE_CMD command/result buffer for the duration of the ioctl call.
    let result = unsafe { libc::ioctl(fd, HDIO_DRIVE_CMD, args.as_mut_ptr()) };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

fn decode_power_mode(args: &[u8; 4]) -> PowerMode {
    if args[2] == 0xff {
        PowerMode::Active
    } else {
        PowerMode::StandbyOrSleeping
    }
}

fn suspend(file: &File, device: &Path) {
    let mut args = [WIN_STANDBYNOW1, 0, 0, 0];
    match drive_cmd(file.as_raw_fd(), &mut args) {
        Ok(()) => {
            debug!("device suspended: {}", device.display());
            return;
        }
        Err(err) => {
            debug!(
                "STANDBY IMMEDIATE 0xe0 failed for {}: {err}; trying 0x94",
                device.display()
            );
        }
    }

    args = [WIN_STANDBYNOW2, 0, 0, 0];
    match drive_cmd(file.as_raw_fd(), &mut args) {
        Ok(()) => debug!("device suspended: {}", device.display()),
        Err(err) => error!("standby ioctl failed for {}: {err}", device.display()),
    }
}

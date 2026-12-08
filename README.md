# hdd-idle

Linux daemon-style utility that watches read/write completion counters in
`/proc/diskstats` and triggers suspending (spindown, standby, etc.) for
matching drives when their counters stop changing. It also forces a suspend
attempt every configured number of cycles. This might be helpful to bring
certain HDDs down which might be awaken unbeknownst to IO counters (like
old USB drives).

## Build

```sh
cargo build --release
make install
```

The executable is written to `target/release/hdd-idle`.

## Run

```sh
sudo RUST_LOG=info ./target/release/hdd-idle
sudo ./target/release/hdd-idle -i 60 -f 10 --dev-pattern '/dev/sd?'
```

Options:

- `-i SECONDS`: check interval, default `120`; zero and negative values are rejected.
- `-f CYCLES`: force suspend after this many cycles, default `5`; zero and negative values are rejected.
- `-d PATTERN`, `--dev-pattern PATTERN`: glob matching full device paths, default `/dev/sd?`.

The first observation establishes a baseline and does not suspend a drive
unless it is also a forced cycle. Later unchanged observations triggers the
suspend/spindown operation of the particular device(s). This generally requires
root privileges or an appropriate capability/device permission setup.

Set `RUST_LOG=debug` for per-device activity messages.

### Existing power state

Before suspending a device whose disk statistics are unchanged, `hdd-idle`
opens the block device with `O_NONBLOCK` and issues the ATA CHECK POWER MODE
command through Linux `HDIO_DRIVE_CMD`. A device reported as
standby/sleeping is not considered. If the state cannot be determined,
the condition is logged and suspension is still attempted.

Sometimes the device may have been woken up without changing the read/write
stats, while this condition is also not reported by the Linux kernel (for
example, for old USB devices). For such situations, the `-f` option may help,
by forcing the suspend operation regardless of what the IO drivers report on
the current state.

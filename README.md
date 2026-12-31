# Hephaestus

A Linux metrics exporter for Prometheus, written in Rust. Hephaestus exposes CPU,
memory, network, disk, hardware sensor, UPS, ZFS, and Docker statistics through a
single `/metrics` endpoint. It can run as a standalone process or as an Unraid
plugin.

Collectors read Linux kernel interfaces or query the relevant service directly;
Prometheus remains responsible for storing samples and calculating counter rates.

- [Quick start](#quick-start)
- [Configuration](#configuration)
- [Collectors and metrics](#collectors-and-metrics)
- [Prometheus integration](#prometheus-integration)
- [Unraid](#unraid)
- [Troubleshooting](#troubleshooting)
- [Development](#development)

## Quick start

### Build from source

Use a current stable Rust toolchain and a Linux host. The project uses Rust's
2024 edition.

```sh
git clone https://github.com/SvetlinZarev/Hephaestus.git
cd Hephaestus
cargo build --release --locked
```

Alternatively, download `hephaestus_linux_amd64` from
[GitHub Releases](https://github.com/SvetlinZarev/Hephaestus/releases) and make it
executable. The release workflow builds a static x86-64 Linux binary. Published
releases may not yet include all features on `main`.

### Start with a minimal configuration

This example needs no Docker, UPS, ZFS, or SMART access, logs to the terminal,
and listens only on localhost. It watches the loopback interface so the example
works without assuming a particular physical interface name.

```sh
cat > config.toml <<'EOF'
[log]
enable_stdout = true
enable_log_file = false

[http]
address = "127.0.0.1"
port = 9123

[collector.network_io]
watch_interfaces = ["lo"] # Replace with your network interfaces.

[collector.disk_smart]
enabled = false

[collector.ups]
enabled = false

[collector.zfs_arc]
enabled = false

[collector.zfs_dataset]
enabled = false

[collector.docker]
enabled = false
EOF

./target/release/hephaestus --config ./config.toml
```

In another terminal:

```sh
curl --fail http://127.0.0.1:9123/metrics
```

Enable the optional collectors as their prerequisites become available. For a
downloaded binary, substitute its executable path for `./target/release/hephaestus`.

## Configuration

Configuration is merged in this order, with later values taking precedence:

1. Built-in defaults.
2. An optional TOML configuration file.
3. Environment variables prefixed with `CFG`.

The default file is `./config.toml`, relative to the process's working directory.
Select another file with either `--config /path/config.toml` or
`--config=/path/config.toml`. A missing file is allowed; omitted settings retain
their defaults. Configuration is read at startup, so restart after changing it.

Print the **effective configuration**, including file and environment overrides,
without starting the server:

```sh
./target/release/hephaestus --config ./config.toml --print-config
```

### Server and logging defaults

| Setting | Default | Meaning |
| --- | --- | --- |
| `http.address` | `"0.0.0.0"` | Listen on all IPv4 interfaces. |
| `http.port` | `9123` | HTTP port. |
| `http.timeout` | `10000` | Timeout for the entire HTTP request, in milliseconds. |
| `log.enable_stdout` | `false` | Write logs to stdout. |
| `log.enable_log_file` | `true` | Write daily rotating log files. |
| `log.log_file_directory` | `"/var/log/hephaestus/"` | Log directory; the process needs write access. |
| `log.level` | `"INFO"` | Default log level. |
| `log.directives` | `[]` | Additional tracing filter directives. |
| `log.max_log_files` | `3` | Maximum number of retained log files. |

Tracing also reads `RUST_LOG`; `log.directives` adds explicit filter directives.
For example:

```toml
[log]
enable_stdout = true
enable_log_file = false
level = "INFO"
directives = ["hephaestus::datasource=debug"]
```

**Network exposure:** the HTTP endpoint has no built-in authentication or TLS.
Keep it on a trusted network, bind to localhost, or protect it with a reverse
proxy and firewall. Metrics can include container names and disk serial numbers.

### Collector settings

Every collector has an `enabled` setting, which defaults to `true`:

```toml
[collector.hwmon]
enabled = true

[collector.memory_usage]
report_swap = true # Defaults to false.

[collector.network_io]
watch_interfaces = ["eth0", "tailscale0"]
```

The default network whitelist is **`["bond0", "tailscale1"]`**. Set
`watch_interfaces` to the names on your host, or network metrics may be absent.
A watch list takes precedence over `ignore_interfaces`; an empty watch list
reports no interfaces.

Configure the NUT server separately from enabling the UPS collector:

```toml
[collector.ups]
enabled = true

[datasource.nut]
address = "127.0.0.1"
port = 3493
```

Use an IP address rather than a hostname for `datasource.nut.address`. The defaults
are `127.0.0.1:3493`; all UPS devices returned by the server are queried.

### Environment overrides

Use double underscores **after `CFG` and between nested configuration keys**:

```sh
CFG__HTTP__ADDRESS=127.0.0.1 \
CFG__HTTP__PORT=9124 \
CFG__LOG__ENABLE_STDOUT=true \
CFG__LOG__ENABLE_LOG_FILE=false \
./target/release/hephaestus --config ./config.toml
```

For example, `CFG__DATASOURCE__NUT__PORT=3494` overrides the NUT port.
`CFG_HTTP__PORT` is not equivalent and will not override the configured port.

## Collectors and metrics

Metric names below are representative, not an exhaustive list. The `/metrics`
response includes `HELP` and `TYPE` information for the available metrics.

| Collector | Source / prerequisite | Representative metrics |
| --- | --- | --- |
| `cpu_usage` | `/proc/stat` | `system_cpu_usage_ratio`, `system_cpu_core_usage_ratio`, CPU time breakdowns |
| `cpu_frequency` | CPU frequency sensors under `/sys/devices/system/cpu` | `system_cpu_core_frequency_hertz` |
| `memory_usage` | `/proc/meminfo` | `system_memory_*_bytes`; optional `system_swap_*_bytes` |
| `network_io` | `/proc/net/dev`; configured interface whitelist | `system_network_receive_bytes_total`, `system_network_transmit_packets_total` |
| `disk_io` | `/proc/diskstats` | `system_disk_read_bytes_total`, `system_disk_write_ops_total` |
| `disk_smart` | `smartctl` on `PATH` and access to disk devices | `system_smart_sata_*`, `system_smart_nvme_*` |
| `thermal` | `/sys/class/thermal` | `system_thermal_zone_celsius` |
| `hwmon` | `/sys/class/hwmon` | `system_hwmon_temperature_celsius`, voltage, current, fan, power, energy, humidity, frequency |
| `ups` | Reachable Network UPS Tools (NUT) server | `system_ups_battery_level_ratio`, `system_ups_load_ratio`, runtime, voltage, power |
| `zfs_arc` | OpenZFS kernel statistics under `/proc/spl/kstat/zfs` | `zfs_arc_hits_total`, `zfs_arc_size_bytes` |
| `zfs_dataset` | OpenZFS dataset statistics under `/proc/spl/kstat/zfs` | `zfs_dataset_reads_total`, `zfs_dataset_written_bytes_total` |
| `docker` | Docker daemon and access to its Unix socket | `docker_cpu_usage_ratio`, `docker_memory_usage_bytes`, network byte counters |

The ordinary `/proc` and `/sys` collectors generally do not require root.
SMART access may require elevated device permissions. Access to the Docker socket
is security-sensitive and is effectively privileged; grant it only to trusted
users. Disable unavailable collectors rather than giving the exporter unnecessary
privileges.

### Units, labels, and interpretation

- **Ratios are not percentages.** `0.8` means 80%. Docker CPU usage is measured in
  units of one logical CPU: `1.0` means one fully busy CPU and `2.0` means two.
  It is not normalized to the host's total CPU count.
- **CPU identity:** per-core metrics use actual CPU IDs, including sparse IDs.
  Newly online CPUs need a baseline before their usage delta can be reported.
- **Counters:** use Prometheus `rate()` or `increase()` for `_total` metrics,
  rather than treating the cumulative value as current throughput.
- **Memory:** used RAM excludes free memory, buffers, cached memory, and
  reclaimable slab. `system_memory_available_bytes` is the kernel's estimate of
  memory available for new allocations. Docker memory usage subtracts inactive
  file cache when the required statistics are available.
- **Disk I/O:** loop, zram, and md devices are excluded; standard `sd*` and NVMe
  partitions are also filtered out. Counts are cumulative, not per-second rates.
- **SMART:** SATA wear level is a remaining-rated-life ratio: `1.0` is new and
  `0.0` is exhausted. Vendor-specific attributes are interpreted only when their
  meaning is recognized. NVMe life-used ratios can exceed `1.0`.
- **NVMe data units:** SMART read/write counters are reported in thousands of
  512-byte units, rounded up. Multiply the reported count by **512,000** for an
  approximate byte total; this is not the disk's logical sector size.
- **Thermal zones:** `zone` is the zone type and `zone_id` identifies the sysfs
  zone, so equal types remain distinct.
- **Hardware sensors:** hwmon labels include `chip`, `chip_name`, `sensor`, and
  `label`. Sensor labels fall back to their sysfs names. Temperature is Celsius;
  humidity is percent, not a ratio. Only current readings and average power are
  collected, not limits, configuration, or alarm attributes. Sysfs enumeration
  IDs such as `hwmon0` and `thermal_zone0` can change between boots.
- **UPS runtime:** only the current `battery.runtime` estimate is reported.
  The configured `battery.runtime.low` threshold is not used as an estimate.
- **ZFS datasets:** snapshots are excluded; a failing dataset or pool is skipped
  without hiding healthy peers.

### Collection and failure behavior

Collection is triggered by `/metrics` requests, with refreshes limited to roughly
once per second. Collectors run concurrently. More frequent requests can receive
the current stored measurements instead of initiating another refresh. CPU usage
needs two samples and waits at least 250 ms when establishing its baseline.

Failed readings are omitted rather than indefinitely reusing their old values.
Malformed required fields are rejected or their containing record is skipped;
genuine zero readings remain valid. RAM and swap failures are handled independently.
Docker CPU usage is unavailable until a baseline exists. SMART standby devices
are skipped without intentionally waking them, while valid health/error-bit reports
remain usable.

**There are currently no per-collector timeouts.** A stalled collector can delay
the entire scrape until `http.timeout` expires. Set the HTTP timeout below your
Prometheus scrape timeout and monitor exporter logs when scrapes fail.

## Prometheus integration

Add a scrape job to your Prometheus configuration:

```yaml
scrape_configs:
  - job_name: hephaestus
    scrape_interval: 15s
    scrape_timeout: 12s
    metrics_path: /metrics
    static_configs:
      - targets: ["127.0.0.1:9123"]
```

Replace the target with the exporter's host address if Prometheus runs elsewhere,
and adjust `http.address` and firewall rules accordingly. The localhost binding
in the quick-start example is not reachable from another machine.

Example PromQL queries:

```promql
# Host CPU usage as a percentage.
100 * system_cpu_usage_ratio

# Receive throughput in bytes per second, by interface.
rate(system_network_receive_bytes_total[5m])

# Docker CPU usage as a percentage of one logical CPU.
100 * docker_cpu_usage_ratio

# Approximate NVMe write throughput in bytes per second.
512000 * rate(system_smart_nvme_data_units_written_total[5m])
```

## Unraid

The repository includes `hephaestus.plg` for **Unraid 7.0 or later**. Install it
through **Plugins → Install Plugin** using:

```text
https://raw.githubusercontent.com/SvetlinZarev/Hephaestus/main/hephaestus.plg
```

The plugin installs the release binary, generates configuration on first install,
and starts the service. Its main paths are:

| Purpose | Path |
| --- | --- |
| Configuration | `/boot/config/plugins/hephaestus/config.toml` |
| Executable | `/usr/local/sbin/hephaestus` |
| Logs | `/var/log/hephaestus/` |
| Service script | `/etc/rc.d/rc.hephaestus` |

After editing the configuration:

```sh
/etc/rc.d/rc.hephaestus restart
```

The script also supports `start` and `stop`. Network interface names, enabled
collectors, and permissions should be checked for the particular Unraid host.

## Troubleshooting

| Symptom | What to check |
| --- | --- |
| Startup fails creating log files | The default log directory needs write access. Use stdout logging or choose a writable directory. |
| No network metrics | Replace the default `bond0`/`tailscale1` whitelist with actual interface names; inspect `/proc/net/dev`. |
| No CPU frequency metrics | The kernel/driver must expose `cpufreq/scaling_cur_freq`. Offline or unsupported CPUs are skipped. |
| No hwmon or thermal readings | Inspect `/sys/class/hwmon` and `/sys/class/thermal`; availability depends on hardware and kernel drivers. |
| No SMART metrics | Check that `smartctl` is installed and on `PATH`, and that the process can access the devices. Standby devices may legitimately have no samples. |
| No UPS metrics | Check the NUT IP address/port and that the server answers `LIST UPS` and `LIST VAR`. |
| No ZFS metrics | OpenZFS must expose `/proc/spl/kstat/zfs`; otherwise disable the ZFS collectors. |
| No Docker metrics | Check the Docker daemon and Unix-socket permissions. A new container's CPU metric needs a second successful sample. |
| Scrapes time out | Inspect logs for slow external services or disk commands. The current timeout applies to the whole HTTP request. |

## Development

Run the checks used by CI:

```sh
cargo test --locked
cargo fmt --all -- --check
cargo clippy --locked -- -D warnings
```

The code separates reading data from exposing metrics:

```text
src/
├── bin/hephaestus.rs     # Configuration, logging, collector setup, server startup
├── config.rs            # TOML/environment configuration and command-line options
├── bootstrap.rs         # Datasource construction and metric registration
├── domain.rs            # Collector and Metric contracts
├── datasource/          # Kernel readers and SMART, Docker, and NUT clients
├── metrics/             # Statistics types, collector configuration, Prometheus output
│   └── util.rs          # Shared measurements and metric-building helpers
└── server/              # Scrape handling, shared state, graceful shutdown
```

To add a collector, define its statistics and datasource contract in `src/metrics`,
implement the reader/client in `src/datasource`, add its configuration to
`src/config.rs`, and register it in `src/bootstrap.rs`. Export the modules from
their respective `mod.rs` files. Follow the existing snapshot-based collectors
so failed or removed readings do not leave stale series behind.

Tests should cover parsing, unit conversion, identity labels, missing/invalid
readings, genuine zeros, failure/recovery, and Prometheus exposition. Filesystem
collectors can use the shared `HardcodedReader` test fixture.

CI also builds a static release binary for `x86_64-unknown-linux-musl`. To reproduce
that build, install the target and your distribution's musl linker/toolchain, then:

```sh
rustup target add x86_64-unknown-linux-musl
cargo build --release --locked --target x86_64-unknown-linux-musl
```

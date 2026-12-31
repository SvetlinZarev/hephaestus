use crate::datasource::Reader;
use crate::metrics::cpu_usage::{CoreStats, CoreUsageStats, CpuUsageStats, DataSource};
use std::collections::BTreeMap;
use std::sync::Mutex;
use tokio::time::{Duration, Instant};

const PATH_PROC_STAT: &str = "/proc/stat";
const MIN_TIME_BETWEEN_MEASUREMENTS: Duration = Duration::from_millis(250);

const CPU_USER: usize = 0;
const CPU_NICE: usize = 1;
const CPU_SYSTEM: usize = 2;
const CPU_IDLE: usize = 3;
const CPU_IOWAIT: usize = 4;
const CPU_IRQ: usize = 5;
const CPU_SOFTIRQ: usize = 6;
const CPU_STEAL: usize = 7;
const CPU_GUEST: usize = 8;
const CPU_GUEST_NICE: usize = 9;
const CPU_STATS_COUNT: usize = 10;

// We sum the first 8 columns for the total (User through Steal) because
// the kernel includes Guest and Guest_Nice inside User and Nice counters.
const CPU_TOTAL_COLUMNS: usize = 8;

#[derive(Clone)]
struct CpuSnapshot {
    total: [u64; CPU_STATS_COUNT],
    cores: BTreeMap<usize, [u64; CPU_STATS_COUNT]>,
}

pub struct CpuUsage<R> {
    reader: R,
    // [user, nice, system, idle, iowait, irq, softirq, steal, guest, guest_nice]
    measurement: Mutex<Option<(Instant, CpuSnapshot)>>,
}

impl<R> CpuUsage<R>
where
    R: Reader,
{
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            measurement: Mutex::new(None),
        }
    }
}

impl<R> DataSource for CpuUsage<R>
where
    R: Reader,
{
    #[tracing::instrument(level = "debug", skip_all)]
    async fn cpu_usage(&self) -> anyhow::Result<CpuUsageStats> {
        let Ok(mut previous) = self.measurement.lock().map(|x| x.clone()) else {
            return Err(anyhow::anyhow!(
                "Failed to retrieve previous CPU usage measurement snapshot due to a poisoned lock"
            ));
        };

        let (timestamp, previous) = match previous.take() {
            Some(previous) => previous,
            None => {
                let measurement = make_measurement(&self.reader).await?;
                (Instant::now(), measurement)
            }
        };

        let time_since_measurement = timestamp.elapsed();
        if time_since_measurement < MIN_TIME_BETWEEN_MEASUREMENTS {
            let to_sleep = MIN_TIME_BETWEEN_MEASUREMENTS.saturating_sub(time_since_measurement);
            tokio::time::sleep(to_sleep).await;
        }

        let current = make_measurement(&self.reader).await?;
        let now = Instant::now();
        let (total_usage, total_breakdown) = calculate_usage(&current.total, &previous.total);
        let cores = current
            .cores
            .iter()
            .filter_map(|(&core, curr)| {
                // Newly online CPUs need a baseline before reporting a delta.
                // Match by actual ID, not row order or the number of CPUs.
                let prev = previous.cores.get(&core)?;
                let (total_usage, breakdown) = calculate_usage(curr, prev);
                Some(CoreUsageStats {
                    core,
                    total_usage,
                    breakdown,
                })
            })
            .collect::<Vec<_>>();

        match self.measurement.lock() {
            Ok(mut guard) => {
                *guard = Some((now, current));
            }
            Err(_) => {
                return Err(anyhow::anyhow!(
                    "Failed to update CPU usage measurement snapshot due to a poisoned lock"
                ));
            }
        }

        Ok(CpuUsageStats {
            total_usage,
            total_breakdown,
            cores,
        })
    }
}

async fn make_measurement<R: Reader>(reader: &R) -> anyhow::Result<CpuSnapshot> {
    let content = reader.read_to_string(PATH_PROC_STAT).await?;
    parse_proc_stat(&content)
}

fn parse_proc_stat(content: &str) -> anyhow::Result<CpuSnapshot> {
    let mut total = None;
    let mut cores = BTreeMap::new();
    for line in content.lines() {
        let mut parts = line.split_whitespace();
        let Some(name) = parts.next() else { continue };
        let core = if name == "cpu" {
            None
        } else {
            let Some(id) = name.strip_prefix("cpu") else {
                continue;
            };

            if id.is_empty() || !id.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }

            let Ok(core) = id.parse::<usize>() else {
                continue;
            };

            Some(core)
        };

        let vals = parts
            .take(CPU_STATS_COUNT)
            .map(str::parse::<u64>)
            .collect::<Result<Vec<_>, _>>()
            .ok()
            .and_then(|values| <[u64; CPU_STATS_COUNT]>::try_from(values).ok());
        let Some(vals) = vals else {
            if core.is_none() {
                anyhow::bail!("Missing or invalid aggregate CPU counters");
            }
            tracing::debug!(cpu=%name, "Skipping CPU usage: invalid or missing counters");
            continue;
        };
        match core {
            None => total = Some(vals),
            Some(core) => {
                cores.insert(core, vals);
            }
        }
    }

    Ok(CpuSnapshot {
        total: total.ok_or_else(|| anyhow::anyhow!("Missing aggregate CPU statistics"))?,
        cores,
    })
}

fn calculate_usage(curr: &[u64; 10], prev: &[u64; 10]) -> (f64, CoreStats) {
    let mut deltas = [0u64; CPU_STATS_COUNT];
    for i in 0..CPU_STATS_COUNT {
        deltas[i] = curr[i].saturating_sub(prev[i]);
    }

    // The kernel includes Guest and Guest_Nice inside User and Nice counters.
    // To calculate the actual total elapsed time, we sum columns 0 through 7.
    let total_delta: u64 = deltas.iter().take(CPU_TOTAL_COLUMNS).sum();
    if total_delta == 0 {
        return (0.0, CoreStats::default());
    }

    let t = total_delta as f64;

    let times = CoreStats {
        user: deltas[CPU_USER] as f64 / t,
        nice: deltas[CPU_NICE] as f64 / t,
        system: deltas[CPU_SYSTEM] as f64 / t,
        idle: deltas[CPU_IDLE] as f64 / t,
        iowait: deltas[CPU_IOWAIT] as f64 / t,
        irq: deltas[CPU_IRQ] as f64 / t,
        softirq: deltas[CPU_SOFTIRQ] as f64 / t,
        steal: deltas[CPU_STEAL] as f64 / t,
        guest: deltas[CPU_GUEST] as f64 / t,
        guest_nice: deltas[CPU_GUEST_NICE] as f64 / t,
    };

    let busy_percentage = 1.0 - times.idle - times.iowait;
    (busy_percentage.max(0.0), times)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::datasource::tests::HardcodedReader;
    use std::time::Duration;

    #[test]
    fn test_parse_proc_stat_valid_input() {
        // Raw string allows us to visualize the file structure exactly as it appears in /proc
        let content = r#"cpu  1100 200 300 400 500 600 700 800 900 1000
cpu0 600 100 150 200 250 300 350 400 450 500
cpu1 500 100 150 200 250 300 350 400 450 500
intr 123456 789
ctxt 987654
"#;

        let result = parse_proc_stat(content).unwrap();
        assert_eq!(result.cores.len(), 2);

        // Values: user nice system idle iowait irq softirq steal guest guest_nice
        assert_eq!(
            result.total,
            [1100, 200, 300, 400, 500, 600, 700, 800, 900, 1000]
        );
        assert_eq!(
            result.cores[&0],
            [600, 100, 150, 200, 250, 300, 350, 400, 450, 500]
        );
        assert_eq!(
            result.cores[&1],
            [500, 100, 150, 200, 250, 300, 350, 400, 450, 500]
        );
    }

    #[test]
    fn test_parse_proc_stat_with_varying_whitespace() {
        // Test that the parser handles the double-space after 'cpu'
        // and potential trailing spaces or empty lines.
        let content = r#"cpu  10 10 10 10 10 10 10 10 10 10 
cpu0 20 20 20 20 20 20 20 20 20 20

"#;

        let result = parse_proc_stat(content).unwrap();
        assert_eq!(result.cores.len(), 1);
        assert_eq!(result.total[0], 10);
        assert_eq!(result.cores[&0][0], 20);
    }

    #[test]
    fn test_parse_proc_stat_preserves_sparse_ids_and_aggregate() {
        let stats = parse_proc_stat(
            "cpu300 30 0 0 70 0 0 0 0 0 0\ncpu2 20 0 0 80 0 0 0 0 0 0\ncpu 50 0 0 150 0 0 0 0 0 0\ncpujunk 999 0 0 0\n",
        )
        .unwrap();
        assert_eq!(stats.total[0], 50);
        assert_eq!(
            stats.cores.keys().copied().collect::<Vec<_>>(),
            vec![2, 300]
        );
        assert_eq!(stats.cores[&2][0], 20);
        assert_eq!(stats.cores[&300][0], 30);
        assert!(parse_proc_stat("cpu2 20 0 0 80\n").is_err());
        assert!(parse_proc_stat("").is_err());
    }

    #[test]
    fn test_invalid_cpu_rows_are_not_fabricated_as_zero() {
        let total = "cpu 0 0 0 100 0 0 0 0 0 0";
        let good = "cpu7 0 0 0 100 0 0 0 0 0 0";
        for bad in [
            "cpu2 invalid 0 0 100 0 0 0 0 0 0",
            "cpu2 0 0 0 100",
            "cpu2 18446744073709551616 0 0 100 0 0 0 0 0 0",
        ] {
            let stats = parse_proc_stat(&format!("{total}\n{bad}\n{good}")).unwrap();
            assert_eq!(stats.cores.keys().copied().collect::<Vec<_>>(), vec![7]);
        }
        assert!(parse_proc_stat("cpu invalid 0 0 100 0 0 0 0 0 0").is_err());
        assert!(parse_proc_stat("cpu 0 0 0 100").is_err());
    }

    fn snapshot(cores: &[(usize, u64, u64)]) -> String {
        let user: u64 = cores.iter().map(|(_, user, _)| user).sum();
        let idle: u64 = cores.iter().map(|(_, _, idle)| idle).sum();
        let mut text = format!("cpu {user} 0 0 {idle} 0 0 0 0 0 0\n");
        for (core, user, idle) in cores {
            text.push_str(&format!("cpu{core} {user} 0 0 {idle} 0 0 0 0 0 0\n"));
        }
        text
    }

    #[tokio::test]
    async fn test_cpu_usage_matches_ids_not_row_order() {
        tokio::time::pause();
        let mut reader = HardcodedReader::new();
        reader.add_response(PATH_PROC_STAT, snapshot(&[(2, 0, 100), (7, 0, 100)]));
        reader.add_response(PATH_PROC_STAT, snapshot(&[(7, 80, 120), (2, 20, 180)]));
        let stats = CpuUsage::new(reader).cpu_usage().await.unwrap();
        assert_eq!(
            stats.cores.iter().map(|c| c.core).collect::<Vec<_>>(),
            vec![2, 7]
        );
        assert!((stats.cores[0].total_usage - 0.2).abs() < f64::EPSILON);
        assert!((stats.cores[1].total_usage - 0.8).abs() < f64::EPSILON);
    }

    #[tokio::test]
    async fn test_cpu_usage_recovers_after_add_remove_and_readd() {
        tokio::time::pause();
        let mut reader = HardcodedReader::new();
        for cores in [
            vec![(0, 0, 100)],
            vec![(0, 50, 150), (7, 10, 100)],
            vec![(0, 100, 200), (7, 90, 120)],
            vec![(7, 130, 180)],
            vec![(0, 10, 100), (7, 180, 230)],
            vec![(0, 60, 150), (7, 230, 280)],
        ] {
            reader.add_response(PATH_PROC_STAT, snapshot(&cores));
        }
        let ds = CpuUsage::new(reader);
        let added = ds.cpu_usage().await.unwrap();
        assert_eq!(
            added.cores.iter().map(|c| c.core).collect::<Vec<_>>(),
            vec![0]
        );
        let ready = ds.cpu_usage().await.unwrap();
        assert_eq!(
            ready.cores.iter().map(|c| c.core).collect::<Vec<_>>(),
            vec![0, 7]
        );
        assert!((ready.cores[1].total_usage - 0.8).abs() < f64::EPSILON);
        let removed = ds.cpu_usage().await.unwrap();
        assert_eq!(
            removed.cores.iter().map(|c| c.core).collect::<Vec<_>>(),
            vec![7]
        );
        let readded = ds.cpu_usage().await.unwrap();
        assert_eq!(
            readded.cores.iter().map(|c| c.core).collect::<Vec<_>>(),
            vec![7]
        );
        let ready_again = ds.cpu_usage().await.unwrap();
        assert_eq!(
            ready_again.cores.iter().map(|c| c.core).collect::<Vec<_>>(),
            vec![0, 7]
        );
        assert!((ready_again.cores[0].total_usage - 0.5).abs() < f64::EPSILON);
    }

    #[tokio::test]
    async fn test_cpu_usage_changed_ids_with_same_core_count() {
        tokio::time::pause();
        let mut reader = HardcodedReader::new();
        reader.add_response(PATH_PROC_STAT, snapshot(&[(0, 0, 100), (2, 0, 100)]));
        reader.add_response(PATH_PROC_STAT, snapshot(&[(0, 50, 150), (7, 80, 120)]));
        let stats = CpuUsage::new(reader).cpu_usage().await.unwrap();
        assert_eq!(stats.cores.len(), 1);
        assert_eq!(stats.cores[0].core, 0);
        assert!((stats.cores[0].total_usage - 0.5).abs() < f64::EPSILON);
    }

    #[test]
    fn test_calculate_usage_standard_usage() {
        // prev: 100 total (all idle)
        let prev = [0, 0, 0, 100, 0, 0, 0, 0, 0, 0];

        // curr: 200 total (added: 20 user, 10 system, 10 iowait, 60 idle)
        let curr = [20, 0, 10, 160, 10, 0, 0, 0, 0, 0];

        let (usage, stats) = calculate_usage(&curr, &prev);

        // Total Delta = (20+0+10+60+10+0+0+0) = 100
        // usage = 1.0 - idle_ratio - iowait_ratio
        // usage = 1.0 - 0.6 - 0.1 = 0.3
        assert!((usage - 0.3).abs() < f64::EPSILON);

        // Individual Stats
        assert!((stats.user - 0.2).abs() < f64::EPSILON);
        assert!((stats.system - 0.1).abs() < f64::EPSILON);
        assert!((stats.idle - 0.6).abs() < f64::EPSILON);
        assert!((stats.iowait - 0.1).abs() < f64::EPSILON);
    }

    #[test]
    fn test_calculate_usage_zero_delta() {
        let prev = [100, 100, 100, 100, 100, 100, 100, 100, 100, 100];
        let curr = [100, 100, 100, 100, 100, 100, 100, 100, 100, 100];

        let (usage, stats) = calculate_usage(&curr, &prev);

        assert_eq!(usage, 0.0);
        assert_eq!(stats.user, 0.0);
        assert_eq!(stats.idle, 0.0);
    }

    #[test]
    fn test_calculate_usage_guest_overlap() {
        // Guest (index 8) and GuestNice (index 9) are usually inside User/Nice.
        let prev = [0u64; 10];
        let curr = [
            10, // user (includes 5 guest)
            0,  // nice
            0,  // system
            90, // idle
            0,  // iowait
            0,  // irq
            0,  // softirq
            0,  // steal
            5,  // guest
            0,  // guest_nice
        ];

        let (usage, stats) = calculate_usage(&curr, &prev);

        assert!((stats.user - 0.1).abs() < f64::EPSILON);
        assert!((stats.guest - 0.05).abs() < f64::EPSILON);
        assert!((usage - 0.1).abs() < f64::EPSILON);
    }

    #[test]
    fn test_calculate_usage_saturating_sub() {
        // Ensure that if counters roll over or are weirdly smaller, we don't panic
        let prev = [200; 10];
        let curr = [100; 10];

        let (usage, _) = calculate_usage(&curr, &prev);
        assert_eq!(usage, 0.0);
    }

    #[tokio::test]
    async fn test_cpu_usage_datasource() {
        // Snapshot A: Baseline (Total 100, Idle 100)
        let snapshot_a = r#"cpu  0 0 0 100 0 0 0 0 0 0
cpu0 0 0 0 100 0 0 0 0 0 0
"#;
        // Snapshot B: First delta (Added 100 jiffies, 50 user, 50 idle) -> 50% usage
        let snapshot_b = r#"cpu  50 0 0 150 0 0 0 0 0 0
cpu0 50 0 0 150 0 0 0 0 0 0
"#;
        // Snapshot C: Second delta (Added 100 jiffies, 80 system, 20 idle) -> 80% usage
        let snapshot_c = r#"cpu  50 0 80 170 0 0 0 0 0 0
cpu0 50 0 80 170 0 0 0 0 0 0
"#;

        let mut reader = HardcodedReader::new();
        reader.add_response(PATH_PROC_STAT, snapshot_a);
        reader.add_response(PATH_PROC_STAT, snapshot_b);
        reader.add_response(PATH_PROC_STAT, snapshot_c);

        let datasource = CpuUsage::new(reader);

        // Pause time to make the 250ms sleep instant
        tokio::time::pause();

        // Assertions for Snapshot A -> B
        let first_stats = datasource.cpu_usage().await.unwrap();
        assert!((first_stats.total_usage - 0.5).abs() < f64::EPSILON);
        assert!((first_stats.total_breakdown.user - 0.5).abs() < f64::EPSILON);
        assert_eq!(first_stats.cores.len(), 1);

        // Advance time so we don't trigger another sleep inside the method
        tokio::time::advance(Duration::from_millis(300)).await;

        // Assertions for Snapshot B -> C
        // Delta: user=0, system=80, idle=20. Total=100.
        // Usage: 1.0 - 0.2 = 0.8
        let second_stats = datasource.cpu_usage().await.unwrap();
        assert!((second_stats.total_usage - 0.8).abs() < f64::EPSILON);
        assert!((second_stats.total_breakdown.system - 0.8).abs() < f64::EPSILON);
        assert!((second_stats.total_breakdown.user - 0.0).abs() < f64::EPSILON);
    }

    #[tokio::test]
    async fn test_cpu_usage_all_metrics_mapping() {
        // Snapshot A: All counters at 100
        let snapshot_a = r#"cpu  100 100 100 100 100 100 100 100 100 100
cpu0 100 100 100 100 100 100 100 100 100 100"#;

        // Snapshot B: Every column increased by a specific unique amount
        // Total Delta (first 8) = 10 + 20 + 30 + 40 + 50 + 60 + 70 + 80 = 360
        let snapshot_b = r#"cpu  110 120 130 140 150 160 170 180 190 200
cpu0 110 120 130 140 150 160 170 180 190 200"#;

        let mut reader = HardcodedReader::new();
        reader.add_response(PATH_PROC_STAT, snapshot_a);
        reader.add_response(PATH_PROC_STAT, snapshot_b);

        let datasource = CpuUsage::new(reader);
        tokio::time::pause();

        let stats = datasource.cpu_usage().await.unwrap();
        let t = 360.0; // The divisor (sum of first 8 deltas)
        let c0 = &stats.cores[0].breakdown;

        // Column 0: User (Delta 10)
        assert!(
            (c0.user - (10.0 / t)).abs() < f64::EPSILON,
            "User ratio fail"
        );

        // Column 1: Nice (Delta 20)
        assert!(
            (c0.nice - (20.0 / t)).abs() < f64::EPSILON,
            "Nice ratio fail"
        );

        // Column 2: System (Delta 30)
        assert!(
            (c0.system - (30.0 / t)).abs() < f64::EPSILON,
            "System ratio fail"
        );

        // Column 3: Idle (Delta 40)
        assert!(
            (c0.idle - (40.0 / t)).abs() < f64::EPSILON,
            "Idle ratio fail"
        );

        // Column 4: IOWait (Delta 50)
        assert!(
            (c0.iowait - (50.0 / t)).abs() < f64::EPSILON,
            "IOWait ratio fail"
        );

        // Column 5: IRQ (Delta 60)
        assert!((c0.irq - (60.0 / t)).abs() < f64::EPSILON, "IRQ ratio fail");

        // Column 6: SoftIRQ (Delta 70)
        assert!(
            (c0.softirq - (70.0 / t)).abs() < f64::EPSILON,
            "SoftIRQ ratio fail"
        );

        // Column 7: Steal (Delta 80)
        assert!(
            (c0.steal - (80.0 / t)).abs() < f64::EPSILON,
            "Steal ratio fail"
        );

        // Column 8: Guest (Delta 90) - Note: divisor is still 360
        assert!(
            (c0.guest - (90.0 / t)).abs() < f64::EPSILON,
            "Guest ratio fail"
        );

        // Column 9: Guest Nice (Delta 100)
        assert!(
            (c0.guest_nice - (100.0 / t)).abs() < f64::EPSILON,
            "GuestNice ratio fail"
        );

        // Usage = 1.0 - idle - iowait
        // Usage = 1.0 - (40/360) - (50/360) = 1.0 - (90/360) = 1.0 - 0.25 = 0.75
        assert!(
            (stats.cores[0].total_usage - 0.75).abs() < f64::EPSILON,
            "Total Usage calculation fail"
        );
    }
}

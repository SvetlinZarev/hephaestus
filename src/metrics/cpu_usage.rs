use crate::domain::{Collector, Metric};

use crate::metrics::no_operation::NoOpCollector;
use crate::metrics::util::{Measurement, into_labels, maybe_gauge};
use prometheus::Registry;
use prometheus::core::Desc;
use prometheus::proto::MetricFamily;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use tokio::time::Instant;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub enabled: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self { enabled: true }
    }
}

pub trait DataSource {
    fn cpu_usage(&self) -> impl Future<Output = anyhow::Result<CpuUsageStats>> + Send;
}

#[derive(Debug, Clone)]
pub struct CpuUsageStats {
    pub total_usage: f64,
    pub total_breakdown: CoreStats,
    pub cores: Vec<CoreUsageStats>,
}

#[derive(Debug, Clone)]
pub struct CoreUsageStats {
    pub core: usize,
    pub total_usage: f64,
    pub breakdown: CoreStats,
}

#[derive(Debug, Clone, Default)]
pub struct CoreStats {
    pub user: f64,
    pub nice: f64,
    pub system: f64,
    pub idle: f64,
    pub iowait: f64,
    pub irq: f64,
    pub softirq: f64,
    pub steal: f64,
    pub guest: f64,
    pub guest_nice: f64,
}

pub struct CpuUsage<T> {
    config: Config,
    data_source: T,
}

impl<T> CpuUsage<T>
where
    T: DataSource,
{
    pub fn new(config: Config, data_source: T) -> Self {
        Self {
            config,
            data_source,
        }
    }
}

impl<T> Metric for CpuUsage<T>
where
    T: DataSource + Send + Sync + 'static,
{
    fn register(self, registry: &Registry) -> anyhow::Result<Box<dyn Collector>> {
        if !self.config.enabled {
            return Ok(Box::new(NoOpCollector::new()));
        }

        let collector = CpuUsageCollector {
            measurement: Measurement::new(),
            data_source: self.data_source,
        };
        registry.register(Box::new(Metrics::new(collector.measurement.clone())?))?;
        Ok(Box::new(collector))
    }
}

#[derive(Clone)]
struct Metrics {
    state: Measurement<CpuUsageSnapshot>,
    total_usage: Desc,
    total_breakdown: Desc,
    core_usage: Desc,
    core_breakdown: Desc,
}

impl Metrics {
    fn new(state: Measurement<CpuUsageSnapshot>) -> anyhow::Result<Self> {
        Ok(Self {
            state,
            total_usage: Desc::new(
                "system_cpu_usage_ratio".into(),
                "Overall CPU usage ratio".into(),
                vec![],
                HashMap::new(),
            )?,
            total_breakdown: Desc::new(
                "system_cpu_time_type_ratio".into(),
                "Overall CPU time breakdown by type".into(),
                vec!["type".into()],
                HashMap::new(),
            )?,
            core_usage: Desc::new(
                "system_cpu_core_usage_ratio".into(),
                "Per-core CPU usage ratio".into(),
                vec!["core".into()],
                HashMap::new(),
            )?,
            core_breakdown: Desc::new(
                "system_cpu_core_time_type_ratio".into(),
                "Per-core CPU time breakdown by type".into(),
                vec!["core".into(), "type".into()],
                HashMap::new(),
            )?,
        })
    }

    fn append_breakdown(
        families: &mut Vec<MetricFamily>,
        desc: &Desc,
        stats: &CoreStats,
        core: Option<&str>,
    ) {
        for (time_type, value) in [
            ("user", stats.user),
            ("nice", stats.nice),
            ("system", stats.system),
            ("idle", stats.idle),
            ("iowait", stats.iowait),
            ("irq", stats.irq),
            ("softirq", stats.softirq),
            ("steal", stats.steal),
            ("guest", stats.guest),
            ("guest_nice", stats.guest_nice),
        ] {
            let labels = if let Some(core) = core {
                into_labels(&[("core", core), ("type", time_type)])
            } else {
                into_labels(&[("type", time_type)])
            };
            maybe_gauge(families, desc, &labels, Some(value));
        }
    }
}

impl prometheus::core::Collector for Metrics {
    fn desc(&self) -> Vec<&Desc> {
        vec![
            &self.total_usage,
            &self.total_breakdown,
            &self.core_usage,
            &self.core_breakdown,
        ]
    }

    fn collect(&self) -> Vec<MetricFamily> {
        self.state
            .read(|snapshot| {
                let stats = &snapshot.stats;
                let mut families = Vec::new();
                maybe_gauge(
                    &mut families,
                    &self.total_usage,
                    &[],
                    Some(stats.total_usage),
                );
                Self::append_breakdown(
                    &mut families,
                    &self.total_breakdown,
                    &stats.total_breakdown,
                    None,
                );
                for core in &stats.cores {
                    let id = core.core.to_string();
                    let labels = into_labels(&[("core", &id)]);
                    maybe_gauge(
                        &mut families,
                        &self.core_usage,
                        &labels,
                        Some(core.total_usage),
                    );
                    Self::append_breakdown(
                        &mut families,
                        &self.core_breakdown,
                        &core.breakdown,
                        Some(&id),
                    );
                }
                families
            })
            .unwrap_or_default()
    }
}

struct CpuUsageSnapshot {
    timestamp: Instant,
    stats: CpuUsageStats,
}

struct CpuUsageCollector<T> {
    measurement: Measurement<CpuUsageSnapshot>,
    data_source: T,
}

#[async_trait::async_trait]
impl<T> Collector for CpuUsageCollector<T>
where
    T: DataSource + Send + Sync + 'static,
{
    #[tracing::instrument(level = "debug", skip_all)]
    async fn collect(&self) -> anyhow::Result<()> {
        let snapshot = self
            .data_source
            .cpu_usage()
            .await
            .inspect_err(|e| tracing::error!(error=?e, "Failed to collect CPU usage statistics"))
            .ok()
            .map(|stats| CpuUsageSnapshot {
                timestamp: Instant::now(),
                stats,
            });
        self.measurement
            .update_if(snapshot, |old, new| old.timestamp < new.timestamp);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prometheus::TextEncoder;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Source(AtomicUsize);
    impl DataSource for Source {
        async fn cpu_usage(&self) -> anyhow::Result<CpuUsageStats> {
            let ids = match self.0.fetch_add(1, Ordering::SeqCst) {
                0 => vec![2, 7],
                1 => vec![7],
                _ => vec![],
            };
            Ok(CpuUsageStats {
                total_usage: 0.5,
                total_breakdown: CoreStats::default(),
                cores: ids
                    .into_iter()
                    .map(|core| CoreUsageStats {
                        core,
                        total_usage: 0.5,
                        breakdown: CoreStats::default(),
                    })
                    .collect(),
            })
        }
    }

    #[tokio::test]
    async fn test_cpu_usage_removes_offline_core_and_breakdown_series() {
        let registry = Registry::new();
        let collector = CpuUsage::new(Config::default(), Source(AtomicUsize::new(0)))
            .register(&registry)
            .unwrap();
        collector.collect().await.unwrap();
        let text = TextEncoder::new()
            .encode_to_string(&registry.gather())
            .unwrap();
        assert!(text.contains("system_cpu_core_usage_ratio{core=\"2\"} 0.5\n"));
        assert!(text.contains("system_cpu_core_usage_ratio{core=\"7\"} 0.5\n"));
        collector.collect().await.unwrap();
        let text = TextEncoder::new()
            .encode_to_string(&registry.gather())
            .unwrap();
        assert!(!text.contains("core=\"2\""));
        assert!(text.contains("core=\"7\""));
        assert!(text.contains("system_cpu_core_time_type_ratio"));
        collector.collect().await.unwrap();
        let text = TextEncoder::new()
            .encode_to_string(&registry.gather())
            .unwrap();
        assert!(!text.contains("system_cpu_core_usage_ratio"));
        assert!(!text.contains("system_cpu_core_time_type_ratio"));
        assert!(text.contains("system_cpu_usage_ratio 0.5\n"));
    }

    struct FailingSource(AtomicUsize);
    impl DataSource for FailingSource {
        async fn cpu_usage(&self) -> anyhow::Result<CpuUsageStats> {
            anyhow::ensure!(self.0.fetch_add(1, Ordering::SeqCst) != 1, "read failed");
            let breakdown = CoreStats {
                user: 0.01,
                nice: 0.02,
                system: 0.03,
                idle: 0.04,
                iowait: 0.05,
                irq: 0.06,
                softirq: 0.07,
                steal: 0.08,
                guest: 0.09,
                guest_nice: 0.1,
            };
            Ok(CpuUsageStats {
                total_usage: 0.5,
                total_breakdown: breakdown.clone(),
                cores: vec![CoreUsageStats {
                    core: 2,
                    total_usage: 0.5,
                    breakdown,
                }],
            })
        }
    }

    #[tokio::test]
    async fn test_cpu_failure_clears_all_metrics_and_recovery_restores_them() {
        let registry = Registry::new();
        let collector = CpuUsage::new(Config::default(), FailingSource(AtomicUsize::new(0)))
            .register(&registry)
            .unwrap();
        assert!(registry.gather().is_empty());
        collector.collect().await.unwrap();
        let families = registry.gather();
        assert_eq!(families.len(), 4);
        let text = TextEncoder::new().encode_to_string(&families).unwrap();
        for (kind, value) in [
            ("user", "0.01"),
            ("nice", "0.02"),
            ("system", "0.03"),
            ("idle", "0.04"),
            ("iowait", "0.05"),
            ("irq", "0.06"),
            ("softirq", "0.07"),
            ("steal", "0.08"),
            ("guest", "0.09"),
            ("guest_nice", "0.1"),
        ] {
            assert!(text.contains(&format!(
                "system_cpu_time_type_ratio{{type=\"{kind}\"}} {value}\n"
            )));
            assert!(text.contains(&format!(
                "system_cpu_core_time_type_ratio{{core=\"2\",type=\"{kind}\"}} {value}\n"
            )));
        }
        collector.collect().await.unwrap();
        assert!(registry.gather().is_empty());
        collector.collect().await.unwrap();
        assert_eq!(registry.gather().len(), 4);
    }

    #[tokio::test]
    async fn test_disabled_cpu_collector_does_not_read() {
        struct UnreachableSource;
        impl DataSource for UnreachableSource {
            async fn cpu_usage(&self) -> anyhow::Result<CpuUsageStats> {
                panic!("disabled datasource called")
            }
        }
        let registry = Registry::new();
        let collector = CpuUsage::new(Config { enabled: false }, UnreachableSource)
            .register(&registry)
            .unwrap();
        collector.collect().await.unwrap();
        assert!(registry.gather().is_empty());
    }
}

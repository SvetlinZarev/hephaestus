use crate::domain::{Collector, Metric};
use crate::metrics::no_operation::NoOpCollector;
use crate::metrics::util::{Measurement, maybe_gauge};
use prometheus::Registry;
use prometheus::core::Desc;
use prometheus::proto::MetricFamily;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use tokio::time::Instant;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub enabled: bool,
    pub report_swap: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: true,
            report_swap: false,
        }
    }
}

#[derive(Default, Debug, Clone, Eq, PartialEq)]
pub struct SwapStats {
    pub total: u64,
    pub used: u64,
    pub free: u64,
}

#[derive(Default, Debug, Clone, Eq, PartialEq)]
pub struct MemoryStats {
    pub total: u64,
    pub used: u64,
    pub free: u64,
    pub available: u64,
    pub buffers: u64,
    pub cache: u64,
}

pub trait DataSource {
    fn swap(&self) -> impl Future<Output = anyhow::Result<SwapStats>> + Send;
    fn memory(&self) -> impl Future<Output = anyhow::Result<MemoryStats>> + Send;
}

#[derive(Debug, Clone)]
pub struct MemoryUsage<T> {
    config: Config,
    data_source: T,
}

impl<T> MemoryUsage<T>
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

impl<T> Metric for MemoryUsage<T>
where
    T: DataSource + Send + Sync + 'static,
{
    fn register(self, registry: &Registry) -> anyhow::Result<Box<dyn Collector>> {
        if !self.config.enabled {
            return Ok(Box::new(NoOpCollector::new()));
        }

        let collector = MemoryUsageCollector {
            measurement: Measurement::new(),
            report_swap: self.config.report_swap,
            data_source: self.data_source,
        };
        registry.register(Box::new(Metrics::new(
            collector.measurement.clone(),
            self.config.report_swap,
        )?))?;
        Ok(Box::new(collector))
    }
}

struct MemorySnapshot {
    timestamp: Instant,
    ram: Option<MemoryStats>,
    swap: Option<SwapStats>,
}

struct Metrics {
    state: Measurement<MemorySnapshot>,
    ram: Vec<Desc>,
    swap: Vec<Desc>,
}

impl Metrics {
    fn new(state: Measurement<MemorySnapshot>, report_swap: bool) -> anyhow::Result<Self> {
        let ram = Self::descriptors(&[
            (
                "system_memory_total_bytes",
                "Total physical RAM installed on the system",
            ),
            (
                "system_memory_used_bytes",
                "Amount of memory currently used by programs (Non-reclaimable)",
            ),
            (
                "system_memory_free_bytes",
                "Amount of memory that is completely unused (does not include cache/buffers)",
            ),
            (
                "system_memory_available_bytes",
                "Estimate of how much memory is available for starting new applications without swapping",
            ),
            (
                "system_memory_buffers_bytes",
                "Memory used by kernel buffers (metadata/raw block storage)",
            ),
            (
                "system_memory_cache_bytes",
                "Memory used by the page cache and reclaimable slab objects",
            ),
        ])?;
        let swap = if report_swap {
            Self::descriptors(&[
                (
                    "system_swap_total_bytes",
                    "Total amount of swap space available",
                ),
                (
                    "system_swap_free_bytes",
                    "Amount of swap space currently unused",
                ),
                (
                    "system_swap_used_bytes",
                    "Amount of swap space currently in use",
                ),
            ])?
        } else {
            Vec::new()
        };
        Ok(Self { state, ram, swap })
    }

    fn descriptors(definitions: &[(&str, &str)]) -> anyhow::Result<Vec<Desc>> {
        definitions
            .iter()
            .map(|(name, help)| {
                Ok(Desc::new(
                    (*name).into(),
                    (*help).into(),
                    vec![],
                    HashMap::new(),
                )?)
            })
            .collect()
    }
}

impl prometheus::core::Collector for Metrics {
    fn desc(&self) -> Vec<&Desc> {
        self.ram.iter().chain(&self.swap).collect()
    }

    fn collect(&self) -> Vec<MetricFamily> {
        self.state
            .read(|snapshot| {
                let mut families = Vec::new();
                if let Some(ram) = &snapshot.ram {
                    for (desc, value) in self.ram.iter().zip([
                        ram.total,
                        ram.used,
                        ram.free,
                        ram.available,
                        ram.buffers,
                        ram.cache,
                    ]) {
                        maybe_gauge(&mut families, desc, &[], Some(value));
                    }
                }
                if let Some(swap) = &snapshot.swap {
                    for (desc, value) in self.swap.iter().zip([swap.total, swap.free, swap.used]) {
                        maybe_gauge(&mut families, desc, &[], Some(value));
                    }
                }
                families
            })
            .unwrap_or_default()
    }
}

struct MemoryUsageCollector<T> {
    measurement: Measurement<MemorySnapshot>,
    report_swap: bool,
    data_source: T,
}

#[async_trait::async_trait]
impl<T> Collector for MemoryUsageCollector<T>
where
    T: DataSource + Send + Sync + 'static,
{
    #[tracing::instrument(level = "debug", skip_all)]
    async fn collect(&self) -> anyhow::Result<()> {
        let swap = if self.report_swap {
            self.data_source
                .swap()
                .await
                .inspect_err(|e| tracing::error!(error=?e, "Failed to collect swap statistics"))
                .ok()
        } else {
            None
        };
        
        let ram = self
            .data_source
            .memory()
            .await
            .inspect_err(|e| tracing::error!(error=?e, "Failed to collect memory statistics"))
            .ok();
        
        let snapshot = MemorySnapshot {
            timestamp: Instant::now(),
            ram,
            swap,
        };
        
        self.measurement
            .update_if(Some(snapshot), |old, new| old.timestamp < new.timestamp);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prometheus::TextEncoder;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Source {
        ram_calls: AtomicUsize,
        swap_calls: AtomicUsize,
    }
    impl Source {
        fn new() -> Self {
            Self {
                ram_calls: AtomicUsize::new(0),
                swap_calls: AtomicUsize::new(0),
            }
        }
    }
    impl DataSource for Source {
        async fn memory(&self) -> anyhow::Result<MemoryStats> {
            let call = self.ram_calls.fetch_add(1, Ordering::SeqCst);
            anyhow::ensure!(!matches!(call, 2 | 3), "RAM read failed");
            Ok(MemoryStats {
                total: 100 + call as u64,
                used: 30,
                free: 50,
                available: 60,
                buffers: 10,
                cache: 10,
            })
        }
        async fn swap(&self) -> anyhow::Result<SwapStats> {
            let call = self.swap_calls.fetch_add(1, Ordering::SeqCst);
            anyhow::ensure!(!matches!(call, 1 | 3), "swap read failed");
            Ok(SwapStats {
                total: 100 + call as u64,
                free: 80,
                used: 20,
            })
        }
    }

    #[tokio::test]
    async fn test_ram_and_swap_failures_are_independent_and_recover() {
        let registry = Registry::new();
        let collector = MemoryUsage::new(
            Config {
                enabled: true,
                report_swap: true,
            },
            Source::new(),
        )
        .register(&registry)
        .unwrap();
        assert!(registry.gather().is_empty());
        collector.collect().await.unwrap();
        assert_eq!(registry.gather().len(), 9);
        let text = TextEncoder::new()
            .encode_to_string(&registry.gather())
            .unwrap();
        for (name, value) in [
            ("total", 100),
            ("used", 30),
            ("free", 50),
            ("available", 60),
            ("buffers", 10),
            ("cache", 10),
        ] {
            assert!(text.contains(&format!("system_memory_{name}_bytes {value}\n")));
        }
        for (name, value) in [("total", 100), ("free", 80), ("used", 20)] {
            assert!(text.contains(&format!("system_swap_{name}_bytes {value}\n")));
        }
        // Swap fails, but RAM is collected again rather than retaining its
        // previous value or being skipped entirely.
        collector.collect().await.unwrap();
        assert_eq!(registry.gather().len(), 6);
        let text = TextEncoder::new()
            .encode_to_string(&registry.gather())
            .unwrap();
        assert!(!text.contains("system_swap_"));
        assert!(text.contains("system_memory_total_bytes 101\n"));
        // RAM fails, but swap recovers independently.
        collector.collect().await.unwrap();
        assert_eq!(registry.gather().len(), 3);
        let text = TextEncoder::new()
            .encode_to_string(&registry.gather())
            .unwrap();
        assert!(!text.contains("system_memory_"));
        assert!(text.contains("system_swap_total_bytes 102\n"));
        collector.collect().await.unwrap();
        assert!(registry.gather().is_empty());
        collector.collect().await.unwrap();
        assert_eq!(registry.gather().len(), 9);
    }

    struct UnreachableSwap;
    impl DataSource for UnreachableSwap {
        async fn memory(&self) -> anyhow::Result<MemoryStats> {
            Ok(MemoryStats::default())
        }
        async fn swap(&self) -> anyhow::Result<SwapStats> {
            panic!("disabled swap datasource called")
        }
    }

    #[tokio::test]
    async fn test_swap_disabled_is_not_read_and_real_zero_values_are_reported() {
        let registry = Registry::new();
        let collector = MemoryUsage::new(Config::default(), UnreachableSwap)
            .register(&registry)
            .unwrap();
        collector.collect().await.unwrap();
        let families = registry.gather();
        assert_eq!(families.len(), 6);
        assert!(
            families
                .iter()
                .all(|f| f.name().starts_with("system_memory_")
                    && f.get_metric()[0].get_gauge().value() == 0.0)
        );
    }

    #[tokio::test]
    async fn test_disabled_memory_collector_does_not_read() {
        struct UnreachableSource;
        impl DataSource for UnreachableSource {
            async fn memory(&self) -> anyhow::Result<MemoryStats> {
                panic!("disabled RAM datasource called")
            }
            async fn swap(&self) -> anyhow::Result<SwapStats> {
                panic!("disabled swap datasource called")
            }
        }
        let registry = Registry::new();
        let collector = MemoryUsage::new(
            Config {
                enabled: false,
                report_swap: true,
            },
            UnreachableSource,
        )
        .register(&registry)
        .unwrap();
        collector.collect().await.unwrap();
        assert!(registry.gather().is_empty());
    }
}

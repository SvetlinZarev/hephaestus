use crate::datasource::Reader;
use crate::metrics::hwmon::{DataSource, HwmonStats, SensorKind, SensorStats};
use tokio::time::Instant;

const HWMON_DIR: &str = "/sys/class/hwmon";

pub struct Hwmon<R> {
    reader: R,
}

impl<R: Reader> Hwmon<R> {
    pub fn new(reader: R) -> Self {
        Self { reader }
    }
}

// Only current readings are collected, not limits, configuration, or alarms.
// See the Linux hwmon sysfs ABI for the units of each sensor type.
fn sensor_type(name: &str) -> Option<(&str, SensorKind, f64)> {
    let (sensor, attribute) = name.rsplit_once('_')?;
    let index_start = sensor.find(|c: char| c.is_ascii_digit())?;
    if !sensor[index_start..].chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let (kind, divisor) = match (&sensor[..index_start], attribute) {
        ("temp", "input") => (SensorKind::Temperature, 1000.0),
        ("in", "input") => (SensorKind::Voltage, 1000.0),
        ("curr", "input") => (SensorKind::Current, 1000.0),
        ("fan", "input") => (SensorKind::Fan, 1.0),
        ("power", "input") => (SensorKind::Power, 1_000_000.0),
        ("power", "average") => (SensorKind::PowerAverage, 1_000_000.0),
        ("energy", "input") => (SensorKind::Energy, 1_000_000.0),
        ("humidity", "input") => (SensorKind::Humidity, 1000.0),
        ("freq", "input") => (SensorKind::Frequency, 1.0),
        _ => return None,
    };
    Some((sensor, kind, divisor))
}

impl<R: Reader> DataSource for Hwmon<R> {
    #[tracing::instrument(level = "debug", skip_all)]
    async fn hwmon(&self) -> anyhow::Result<HwmonStats> {
        let mut sensors = Vec::new();
        for chip in self.reader.read_dir(HWMON_DIR).await? {
            let Some(index) = chip.name.strip_prefix("hwmon") else {
                continue;
            };

            // Sysfs class entries are symlinks; do not filter using is_dir.
            if index.is_empty() || !index.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }

            let chip_name = self
                .reader
                .read_to_string(chip.path.join("name"))
                .await
                .map(|name| name.trim().to_owned())
                .ok()
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| chip.name.clone());

            let entries = match self.reader.read_dir(&chip.path).await {
                Ok(entries) => entries,
                Err(e) => {
                    tracing::debug!(chip=%chip.name, error=%e, "Skipping hardware monitor: cannot list sensors");
                    continue;
                }
            };

            for entry in entries {
                let Some((sensor, kind, divisor)) = sensor_type(&entry.name) else {
                    continue;
                };

                let raw = match self.reader.read_to_string(&entry.path).await {
                    Ok(raw) => raw,
                    Err(e) => {
                        tracing::debug!(chip=%chip.name, sensor=%sensor, error=%e, "Skipping hardware sensor: cannot read value");
                        continue;
                    }
                };

                let Ok(value) = raw.trim().parse::<i64>() else {
                    tracing::debug!(chip=%chip.name, sensor=%sensor, raw=%raw.trim(), "Skipping hardware sensor: cannot parse value");
                    continue;
                };

                let label = self
                    .reader
                    .read_to_string(chip.path.join(format!("{sensor}_label")))
                    .await
                    .map(|label| label.trim().to_owned())
                    .ok()
                    .filter(|label| !label.is_empty())
                    .unwrap_or_else(|| sensor.to_owned());

                sensors.push(SensorStats {
                    chip: chip.name.clone(),
                    chip_name: chip_name.clone(),
                    sensor: sensor.to_owned(),
                    label,
                    kind,
                    value: value as f64 / divisor,
                });
            }
        }

        Ok(HwmonStats {
            timestamp: Instant::now(),
            sensors,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::datasource::tests::HardcodedReader;

    #[tokio::test]
    async fn missing_directory_returns_error() {
        assert!(Hwmon::new(HardcodedReader::new()).hwmon().await.is_err());
    }

    #[tokio::test]
    async fn empty_directory_returns_no_sensors() {
        let mut reader = HardcodedReader::new();
        reader.add_response(HWMON_DIR, "");
        assert!(Hwmon::new(reader).hwmon().await.unwrap().sensors.is_empty());
    }

    #[tokio::test]
    async fn parses_readings_and_converts_units() {
        let mut reader = HardcodedReader::new();
        let chip = "/sys/class/hwmon/hwmon0";
        reader.add_response(format!("{chip}/name"), " test_chip\n");
        let readings = [
            ("temp1_input", "-5500\n", SensorKind::Temperature, -5.5),
            ("in0_input", "1250", SensorKind::Voltage, 1.25),
            ("curr1_input", "2500", SensorKind::Current, 2.5),
            ("fan1_input", "1200", SensorKind::Fan, 1200.0),
            ("power1_input", "12500000", SensorKind::Power, 12.5),
            ("power1_average", "10000000", SensorKind::PowerAverage, 10.0),
            ("energy1_input", "42000000", SensorKind::Energy, 42.0),
            ("humidity1_input", "45500", SensorKind::Humidity, 45.5),
            (
                "freq1_input",
                "1500000000",
                SensorKind::Frequency,
                1_500_000_000.0,
            ),
        ];
        for (file, raw, _, _) in readings {
            reader.add_response(format!("{chip}/{file}"), raw);
        }
        reader.add_response(format!("{chip}/temp1_label"), " CPU Package\n");
        let stats = Hwmon::new(reader).hwmon().await.unwrap();
        assert_eq!(stats.sensors.len(), readings.len());
        for (_, _, kind, value) in readings {
            let sensor = stats.sensors.iter().find(|s| s.kind == kind).unwrap();
            assert_eq!(sensor.value, value);
            assert_eq!(sensor.chip, "hwmon0");
            assert_eq!(sensor.chip_name, "test_chip");
            if kind == SensorKind::Temperature {
                assert_eq!(sensor.label, "CPU Package");
            } else {
                assert_eq!(sensor.label, sensor.sensor);
            }
        }
    }

    #[tokio::test]
    async fn skips_invalid_and_unrelated_files_and_keeps_distinct_chips() {
        let mut reader = HardcodedReader::new();
        for chip in ["hwmon0", "hwmon1"] {
            let path = format!("{HWMON_DIR}/{chip}");
            reader.add_response(format!("{path}/name"), "spd5118");
            reader.add_response(format!("{path}/temp1_input"), "42000");
            reader.add_response(format!("{path}/temp2_input"), "invalid");
            reader.add_response(format!("{path}/temp3_input"), "NaN");
            reader.add_response(format!("{path}/temp4_input"), "9223372036854775808");
            reader.add_response(format!("{path}/temp1_max"), "80000");
            reader.add_response(format!("{path}/temp1_alarm"), "0");
            reader.add_response(format!("{path}/temp_input"), "42000");
            reader.add_response(format!("{path}/temp1junk_input"), "42000");
            reader.add_response(format!("{path}/unknown1_input"), "42000");
        }
        reader.add_response(format!("{HWMON_DIR}/other/temp1_input"), "42000");
        reader.add_response(format!("{HWMON_DIR}/hwmonbad/temp1_input"), "42000");
        let stats = Hwmon::new(reader).hwmon().await.unwrap();
        assert_eq!(stats.sensors.len(), 2);
        assert_ne!(stats.sensors[0].chip, stats.sensors[1].chip);
        assert_eq!(stats.sensors[0].chip_name, stats.sensors[1].chip_name);
    }

    #[tokio::test]
    async fn missing_or_empty_names_and_labels_fall_back() {
        let mut reader = HardcodedReader::new();
        reader.add_response(format!("{HWMON_DIR}/hwmon0/temp1_input"), "0");
        reader.add_response(format!("{HWMON_DIR}/hwmon1/temp1_input"), "1000");
        reader.add_response(format!("{HWMON_DIR}/hwmon1/name"), " \n");
        reader.add_response(format!("{HWMON_DIR}/hwmon1/temp1_label"), " \n");
        let stats = Hwmon::new(reader).hwmon().await.unwrap();
        assert_eq!(stats.sensors.len(), 2);
        for sensor in stats.sensors {
            assert_eq!(sensor.chip_name, sensor.chip);
            assert_eq!(sensor.label, "temp1");
        }
    }

    #[tokio::test]
    async fn unreadable_sensor_does_not_hide_other_sensors() {
        use crate::datasource::{DirEntry, TokioReader};
        use std::path::{Path, PathBuf};

        // Redirect only the class directory to a fixture containing symlinks,
        // like real sysfs. An input symlink with a missing target is unreadable.
        struct FixtureReader(PathBuf);
        impl Reader for FixtureReader {
            async fn read_to_string(
                &self,
                path: impl AsRef<Path> + Send,
            ) -> std::io::Result<String> {
                TokioReader::new().read_to_string(path).await
            }
            async fn read_dir(
                &self,
                path: impl AsRef<Path> + Send,
            ) -> std::io::Result<Vec<DirEntry>> {
                let path = if path.as_ref() == Path::new(HWMON_DIR) {
                    self.0.clone()
                } else {
                    path.as_ref().to_owned()
                };
                // Unlike metadata-based listing, keep dangling symlinks so
                // read_to_string exercises the per-sensor error handling.
                let mut entries = Vec::new();
                let mut dir = tokio::fs::read_dir(path).await?;
                while let Some(entry) = dir.next_entry().await? {
                    entries.push(DirEntry {
                        name: entry.file_name().to_string_lossy().into_owned(),
                        path: entry.path(),
                        is_dir: false,
                    });
                }
                Ok(entries)
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let device = dir.path().join("device");
        std::fs::create_dir(&device).unwrap();
        std::fs::write(device.join("name"), "test").unwrap();
        std::fs::write(device.join("temp1_input"), "42000").unwrap();
        std::os::unix::fs::symlink(device.join("missing"), device.join("temp2_input")).unwrap();
        std::os::unix::fs::symlink(&device, dir.path().join("hwmon0")).unwrap();
        std::os::unix::fs::symlink(device.join("missing"), dir.path().join("hwmon1")).unwrap();
        let stats = Hwmon::new(FixtureReader(dir.path().to_owned()))
            .hwmon()
            .await
            .unwrap();
        assert_eq!(stats.sensors.len(), 1);
        assert_eq!(stats.sensors[0].value, 42.0);
    }
}

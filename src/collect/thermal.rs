use std::collections::{BTreeSet, HashMap};

use crate::model::{Alert, Level, PowerRail, Sensor, Thermal, Val};
use crate::source::Host;

use super::Ctx;

const FAILED_SENSOR_RETRY_MS: u64 = 60_000;

pub struct ThermalCollector {
    failed: HashMap<String, (u64, String)>,
}

impl ThermalCollector {
    pub fn new() -> Self {
        Self {
            failed: HashMap::new(),
        }
    }

    pub fn sample(&mut self, host: &dyn Host, ctx: &Ctx) -> (Thermal, Vec<Alert>) {
        let mut sensors = Vec::new();
        let mut fans_rpm = Vec::new();
        let mut power_rails = Vec::new();
        let mut unreadable_sensors: BTreeSet<_> = self
            .failed
            .values()
            .filter(|(retry_at, _)| ctx.now_unix_ms < *retry_at)
            .map(|(_, name)| name.clone())
            .collect();
        let mut critical: Option<f64> = None;
        for zone in host.list("/sys/class/thermal").unwrap_or_default() {
            if !zone.starts_with("thermal_zone") {
                continue;
            }
            let base = format!("/sys/class/thermal/{zone}");
            let name = host
                .read(&format!("{base}/device/path"))
                .ok()
                .and_then(|path| {
                    path.trim()
                        .rsplit('.')
                        .next()
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                })
                .or_else(|| text(host, &format!("{base}/type")));
            if let Some(name) = name {
                if let Some(temp_c) =
                    self.temperature(host, &format!("{base}/temp"), &name, ctx.now_unix_ms)
                {
                    sensors.push(Sensor { name, temp_c });
                } else {
                    unreadable_sensors.insert(name);
                }
            }
            for file in host.list(&base).unwrap_or_default() {
                let Some(trip) = file
                    .strip_suffix("_type")
                    .filter(|s| s.starts_with("trip_point_"))
                else {
                    continue;
                };
                if text(host, &format!("{base}/{file}")).as_deref() == Some("critical")
                    && let Some(temp) = scaled(host, &format!("{base}/{trip}_temp"), 1000.0)
                {
                    critical = Some(critical.map_or(temp, |old| old.min(temp)));
                }
            }
        }
        for hwmon in host.list("/sys/class/hwmon").unwrap_or_default() {
            let base = format!("/sys/class/hwmon/{hwmon}");
            let Some(name) = text(host, &format!("{base}/name")) else {
                continue;
            };
            if name.starts_with("acpitz") {
                continue;
            }
            let mut powers = BTreeSet::new();
            for file in host.list(&base).unwrap_or_default() {
                if let Some(stem) = numbered(&file, "temp", "_input") {
                    let label = text(host, &format!("{base}/{stem}_label"));
                    let sensor_name = label
                        .map_or_else(|| name.clone(), |l| format!("{name} {}", l.to_lowercase()));
                    if let Some(temp_c) = self.temperature(
                        host,
                        &format!("{base}/{file}"),
                        &sensor_name,
                        ctx.now_unix_ms,
                    ) {
                        sensors.push(Sensor {
                            name: sensor_name,
                            temp_c,
                        });
                    } else {
                        unreadable_sensors.insert(sensor_name);
                    }
                } else if numbered(&file, "fan", "_input").is_some() {
                    if let Some(rpm) =
                        text(host, &format!("{base}/{file}")).and_then(|s| s.parse().ok())
                    {
                        fans_rpm.push(rpm);
                    }
                } else if let Some(stem) = numbered(&file, "power", "_input")
                    .or_else(|| numbered(&file, "power", "_average"))
                    && name != "acpi_fan"
                {
                    powers.insert(stem.to_owned());
                }
            }
            for stem in powers {
                let label = text(host, &format!("{base}/{stem}_label"));
                if name == "spbm"
                    && !matches!(label.as_deref(), Some("sys_total" | "soc_pkg" | "dc_input"))
                {
                    continue;
                }
                if let Some(watts) = scaled(host, &format!("{base}/{stem}_input"), 1_000_000.0)
                    .or_else(|| scaled(host, &format!("{base}/{stem}_average"), 1_000_000.0))
                    && (name != "spbm" || watts < 4_294_967.295)
                {
                    power_rails.push(PowerRail {
                        name: label.unwrap_or_else(|| format!("{name} {stem}")),
                        watts,
                    });
                }
            }
        }
        sensors.sort_by(|a, b| {
            b.temp_c
                .total_cmp(&a.temp_c)
                .then_with(|| a.name.cmp(&b.name))
        });
        let level = match (sensors.first(), critical) {
            (Some(sensor), Some(crit)) if sensor.temp_c >= crit - 5.0 => Level::Crit,
            (Some(sensor), Some(crit)) if sensor.temp_c >= crit - 15.0 => Level::Warn,
            _ => Level::Ok,
        };
        let mut alerts = Vec::new();
        if level != Level::Ok
            && let (Some(sensor), Some(crit)) = (sensors.first(), critical)
        {
            alerts.push(Alert {
                level,
                source: "thermal".into(),
                message: format!(
                    "{} at {:.0}°C (critical {crit:.0}°C)",
                    sensor.name, sensor.temp_c
                ),
            });
        }
        (
            Thermal {
                sensors,
                fans_rpm,
                power_rails,
                unreadable_sensors: unreadable_sensors.into_iter().collect(),
                critical_c: critical
                    .map(Val::Ok)
                    .unwrap_or_else(|| Val::na("not supported")),
                level,
            },
            alerts,
        )
    }

    fn temperature(
        &mut self,
        host: &dyn Host,
        path: &str,
        name: &str,
        now_unix_ms: u64,
    ) -> Option<f64> {
        if self
            .failed
            .get(path)
            .is_some_and(|(retry_at, _)| now_unix_ms < *retry_at)
        {
            return None;
        }
        let temp = scaled(host, path, 1000.0);
        if temp.is_some() {
            self.failed.remove(path);
        } else {
            self.failed.insert(
                path.to_owned(),
                (
                    now_unix_ms.saturating_add(FAILED_SENSOR_RETRY_MS),
                    name.to_owned(),
                ),
            );
        }
        temp
    }
}

impl Default for ThermalCollector {
    fn default() -> Self {
        Self::new()
    }
}

fn text(host: &dyn Host, path: &str) -> Option<String> {
    let text = host.read(path).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn scaled(host: &dyn Host, path: &str, divisor: f64) -> Option<f64> {
    Some(text(host, path)?.parse::<i64>().ok()? as f64 / divisor)
}

fn numbered<'a>(file: &'a str, prefix: &str, suffix: &str) -> Option<&'a str> {
    let stem = file.strip_suffix(suffix)?;
    let digits = stem.strip_prefix(prefix)?;
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).then_some(stem)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::source::fixture::{FixtureHost, FixtureMeta};
    use std::{cell::Cell, fs, io, path::Path, time::Duration};

    struct FailingTemperatures {
        reads: Cell<usize>,
        recovered: Cell<bool>,
    }

    impl Host for FailingTemperatures {
        fn read(&self, path: &str) -> io::Result<String> {
            match path {
                "/sys/class/thermal/thermal_zone0/type" => Ok("TSOC".into()),
                "/sys/class/hwmon/hwmon0/name" => Ok("mt7925_phy0".into()),
                "/sys/class/thermal/thermal_zone0/temp" | "/sys/class/hwmon/hwmon0/temp1_input" => {
                    self.reads.set(self.reads.get() + 1);
                    if self.recovered.get() {
                        Ok("45000".into())
                    } else if path.ends_with("/temp") {
                        Ok("invalid".into())
                    } else {
                        Err(io::ErrorKind::Other.into())
                    }
                }
                _ => Err(io::ErrorKind::NotFound.into()),
            }
        }
        fn list(&self, path: &str) -> io::Result<Vec<String>> {
            Ok(match path {
                "/sys/class/thermal" => vec!["thermal_zone0".into()],
                "/sys/class/hwmon" => vec!["hwmon0".into()],
                "/sys/class/hwmon/hwmon0" => vec!["temp1_input".into()],
                _ => Vec::new(),
            })
        }
        fn read_link(&self, _: &str) -> io::Result<String> {
            Err(io::ErrorKind::NotFound.into())
        }
        fn statvfs(&self, _: &str) -> io::Result<crate::source::FsStat> {
            Err(io::ErrorKind::NotFound.into())
        }
        fn http_get(&self, _: u16, _: &str, _: Duration) -> io::Result<String> {
            Err(io::ErrorKind::NotFound.into())
        }
        fn docker_get(&self, _: &str) -> io::Result<String> {
            Err(io::ErrorKind::NotFound.into())
        }
        fn nvme_smart(&self, _: &str) -> io::Result<crate::model::Smart> {
            Err(io::ErrorKind::NotFound.into())
        }
        fn euid(&self) -> u32 {
            1000
        }
        fn page_size(&self) -> u64 {
            4096
        }
        fn clock_ticks(&self) -> u64 {
            100
        }
    }

    #[test]
    fn failed_temperatures_back_off_for_a_minute_and_recover() {
        let host = FailingTemperatures {
            reads: Cell::new(0),
            recovered: Cell::new(false),
        };
        let cfg = Config::default();
        let mut ctx = Ctx {
            now_unix_ms: 0,
            dt_secs: None,
            cfg: &cfg,
        };
        let mut collector = ThermalCollector::new();
        let expected_names = vec!["TSOC", "mt7925_phy0"];
        let (thermal, _) = collector.sample(&host, &ctx);
        assert_eq!(thermal.unreadable_sensors, expected_names);
        assert!(thermal.sensors.is_empty());
        assert_eq!(host.reads.get(), 2);
        host.recovered.set(true);
        for now in [5_000, 59_999] {
            ctx.now_unix_ms = now;
            let (thermal, _) = collector.sample(&host, &ctx);
            assert_eq!(thermal.unreadable_sensors, expected_names);
            assert!(thermal.sensors.is_empty());
            assert_eq!(host.reads.get(), 2);
        }
        ctx.now_unix_ms = 60_000;
        let (thermal, _) = collector.sample(&host, &ctx);
        assert!(thermal.unreadable_sensors.is_empty());
        assert_eq!(host.reads.get(), 4);
        assert_eq!(
            thermal
                .sensors
                .iter()
                .map(|s| (s.name.as_str(), s.temp_c))
                .collect::<Vec<_>>(),
            vec![("TSOC", 45.0), ("mt7925_phy0", 45.0)]
        );
        ctx.now_unix_ms += 1;
        collector.sample(&host, &ctx);
        assert_eq!(host.reads.get(), 6);
    }

    fn put(root: &Path, path: &str, text: &str) {
        let path = root.join("root").join(path.trim_start_matches('/'));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn sample(root: &Path) -> (Thermal, Vec<Alert>) {
        let host = FixtureHost::open(
            root,
            &FixtureMeta {
                steps: 1,
                dt_ms: 1000,
                euid: 1000,
                page_size: 4096,
                clock_ticks: 100,
                redacted: true,
                step_dt_ms: Vec::new(),
            },
        )
        .unwrap();
        let cfg = Config::default();
        let ctx = Ctx {
            now_unix_ms: 0,
            dt_secs: None,
            cfg: &cfg,
        };
        ThermalCollector::new().sample(&host, &ctx)
    }

    #[test]
    fn acpi_fan_power_is_not_a_system_power_rail() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let base = "/sys/class/hwmon/hwmon0";
        put(root, &format!("{base}/name"), "acpi_fan");
        put(root, &format!("{base}/fan1_input"), "2");
        put(root, &format!("{base}/power1_input"), "5000");
        put(root, &format!("{base}/power2_average"), "5000");
        let (thermal, _) = sample(root);
        assert!(thermal.power_rails.is_empty());
        assert_eq!(thermal.fans_rpm, vec![2]);
    }

    #[test]
    fn spbm_only_reports_selected_rails_with_valid_readings() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let base = "/sys/class/hwmon/hwmon0";
        put(root, &format!("{base}/name"), "spbm");
        for (i, label, input) in [
            (1, "sys_total", "50000000"),
            (2, "soc_pkg", "30000000"),
            (3, "gpu", "10000000"),
            (4, "dc_input", "55000000"),
            (5, "sys_total", "4294967295000"),
            (6, "soc_pkg", "4294967296000"),
        ] {
            put(root, &format!("{base}/power{i}_label"), label);
            put(root, &format!("{base}/power{i}_input"), input);
        }
        put(root, &format!("{base}/power7_input"), "1000000");
        let (thermal, _) = sample(root);
        assert_eq!(
            thermal.power_rails,
            vec![
                PowerRail {
                    name: "sys_total".into(),
                    watts: 50.0,
                },
                PowerRail {
                    name: "soc_pkg".into(),
                    watts: 30.0,
                },
                PowerRail {
                    name: "dc_input".into(),
                    watts: 55.0,
                },
            ]
        );
    }

    #[test]
    fn unreadable_wifi_temperature_remains_visible_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        put(root, "/sys/class/hwmon/hwmon0/name", "mt7925_phy0");
        fs::write(
            root.join("lists.json"),
            r#"{"/sys/class/hwmon/hwmon0":["name","temp1_input"]}"#,
        )
        .unwrap();
        fs::write(
            root.join("errors.json"),
            r#"{"/sys/class/hwmon/hwmon0/temp1_input":"other"}"#,
        )
        .unwrap();
        let (thermal, _) = sample(root);
        assert_eq!(thermal.unreadable_sensors, vec!["mt7925_phy0"]);
        assert!(thermal.sensors.is_empty());
    }

    #[test]
    fn unreadable_sensor_names_are_sorted_deduplicated_and_labelled() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let zone = "/sys/class/thermal/thermal_zone0";
        put(root, &format!("{zone}/device/path"), "\\_TZ_.TSOC");
        put(root, &format!("{zone}/type"), "acpitz");
        put(root, &format!("{zone}/temp"), "invalid");
        put(root, "/sys/class/thermal/thermal_zone1/type", "TGPU");
        let hwmon = "/sys/class/hwmon/hwmon0";
        put(root, &format!("{hwmon}/name"), "nvme");
        for i in 1..=2 {
            put(root, &format!("{hwmon}/temp{i}_label"), "Composite");
            put(root, &format!("{hwmon}/temp{i}_input"), "invalid");
        }
        put(root, "/sys/class/hwmon/hwmon1/name", "acpitz");
        put(root, "/sys/class/hwmon/hwmon1/temp1_input", "invalid");
        let (thermal, _) = sample(root);
        assert_eq!(
            thermal.unreadable_sensors,
            vec!["TGPU", "TSOC", "nvme composite"]
        );
        assert!(thermal.sensors.is_empty());
    }

    #[test]
    fn named_sensors_ignore_acpi_hwmon_layout_and_report_rails() {
        for split_acpi in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let zone = "/sys/class/thermal/thermal_zone5";
            put(root, &format!("{zone}/device/path"), "\\_TZ_.TGPU\n");
            put(root, &format!("{zone}/type"), "acpitz");
            put(root, &format!("{zone}/temp"), "100000");
            put(root, &format!("{zone}/trip_point_0_type"), "critical");
            put(root, &format!("{zone}/trip_point_0_temp"), "104800");
            for i in 0..7 {
                let base = if split_acpi {
                    format!("/sys/class/hwmon/hwmon{i}")
                } else {
                    "/sys/class/hwmon/hwmon0".into()
                };
                put(
                    root,
                    &format!("{base}/name"),
                    &if split_acpi {
                        format!("acpitz_{i}")
                    } else {
                        "acpitz".into()
                    },
                );
                put(root, &format!("{base}/temp{}_input", i + 1), "150000");
            }
            let nvme = "/sys/class/hwmon/hwmon42";
            put(root, &format!("{nvme}/name"), "nvme");
            put(root, &format!("{nvme}/temp1_label"), "Composite");
            put(root, &format!("{nvme}/temp1_input"), "41000");
            let power = "/sys/class/hwmon/hwmon99";
            put(root, &format!("{power}/name"), "spark_hwmon");
            put(root, &format!("{power}/power1_input"), "12500000");
            put(root, &format!("{power}/power1_average"), "10000000");
            put(root, &format!("{power}/power1_label"), "CPU");
            put(root, &format!("{power}/fan1_input"), "2100");
            let (thermal, alerts) = sample(root);
            assert_eq!(
                thermal.sensors,
                vec![
                    Sensor {
                        name: "TGPU".into(),
                        temp_c: 100.0
                    },
                    Sensor {
                        name: "nvme composite".into(),
                        temp_c: 41.0
                    },
                ]
            );
            assert_eq!(thermal.critical_c, Val::Ok(104.8));
            assert_eq!(thermal.level, Level::Crit);
            assert_eq!(alerts[0].message, "TGPU at 100°C (critical 105°C)");
            assert_eq!(thermal.fans_rpm, vec![2100]);
            assert_eq!(
                thermal.power_rails,
                vec![PowerRail {
                    name: "CPU".into(),
                    watts: 12.5
                }]
            );
        }
    }
}

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::model::{BlockDev, Disk, Filesystem, Val};
use crate::source::Host;

use super::{Ctx, parse_psi_avg10, rate};

pub struct DiskCollector {
    previous: BTreeMap<String, (u64, u64)>,
}

impl DiskCollector {
    pub fn new() -> Self {
        Self {
            previous: BTreeMap::new(),
        }
    }

    pub fn sample(&mut self, host: &dyn Host, ctx: &Ctx) -> Disk {
        let mut devices = Vec::new();
        let mut next = BTreeMap::new();
        for line in host.read("/proc/diskstats").unwrap_or_default().lines() {
            let fields: Vec<_> = line.split_whitespace().collect();
            let Some(name) = fields.get(2).copied().filter(|name| whole_disk(name)) else {
                continue;
            };
            let sectors = |index: usize| fields.get(index)?.parse::<u64>().ok()?.checked_mul(512);
            let (Some(read), Some(write)) = (sectors(5), sectors(9)) else {
                continue;
            };
            let previous = self.previous.get(name);
            let per_second = |old, current| {
                rate(old, current, ctx.dt_secs)
                    .map(Val::Ok)
                    .unwrap_or_else(|| Val::na("warming up"))
            };
            let (temp_c, smart) = if let Some(ctrl) = nvme_controller(name) {
                let smart = if host.euid() == 0 {
                    host.nvme_smart(ctrl).into()
                } else {
                    Val::na("needs root")
                };
                (nvme_temp(host, ctrl), smart)
            } else {
                (Val::na("not supported"), Val::na("not supported"))
            };
            devices.push(BlockDev {
                name: name.into(),
                read_bytes_per_s: per_second(previous.map(|p| p.0), read),
                write_bytes_per_s: per_second(previous.map(|p| p.1), write),
                temp_c,
                smart,
            });
            next.insert(name.into(), (read, write));
        }
        self.previous = next;
        devices.sort_by(|a, b| a.name.cmp(&b.name));

        let mut seen = BTreeSet::new();
        let mut filesystems = Vec::new();
        for line in host.read("/proc/mounts").unwrap_or_default().lines() {
            let mut fields = line.split_whitespace();
            let (Some(device), Some(mount), Some(kind)) =
                (fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            if !["ext4", "xfs", "btrfs", "zfs", "f2fs", "vfat", "exfat"].contains(&kind)
                || seen.contains(device)
            {
                continue;
            }
            let mount = mount
                .replace("\\040", " ")
                .replace("\\011", "\t")
                .replace("\\012", "\n")
                .replace("\\134", "\\");
            if let Ok(stat) = host.statvfs(&mount) {
                seen.insert(device);
                filesystems.push(Filesystem {
                    mount,
                    total_bytes: stat.total_bytes,
                    avail_bytes: stat.avail_bytes,
                    used_bytes: stat
                        .total_bytes
                        .saturating_sub(stat.free_bytes.unwrap_or(stat.avail_bytes)),
                });
            }
        }
        filesystems.sort_by(|a, b| a.mount.cmp(&b.mount));
        let io_pressure_some_avg10 = host
            .read("/proc/pressure/io")
            .ok()
            .and_then(|s| parse_psi_avg10(&s, "some"))
            .filter(|v| v.is_finite() && *v >= 0.0)
            .map(Val::Ok)
            .unwrap_or_else(|| Val::na("not supported"));
        Disk {
            devices,
            filesystems,
            io_pressure_some_avg10,
        }
    }
}

impl Default for DiskCollector {
    fn default() -> Self {
        Self::new()
    }
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn nvme_controller(name: &str) -> Option<&str> {
    let (controller, namespace) = name.strip_prefix("nvme")?.split_once('n')?;
    (digits(controller) && digits(namespace)).then(|| &name[..4 + controller.len()])
}

fn whole_disk(name: &str) -> bool {
    nvme_controller(name).is_some()
        || ["sd", "vd"].iter().any(|prefix| {
            name.strip_prefix(prefix).is_some_and(|suffix| {
                !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_lowercase())
            })
        })
        || name.strip_prefix("mmcblk").is_some_and(digits)
}

fn nvme_temp(host: &dyn Host, ctrl: &str) -> Val<f64> {
    let temperature = |base: &str| {
        host.read(&format!("{base}/temp1_input"))
            .ok()?
            .trim()
            .parse::<i64>()
            .ok()
            .map(|v| v as f64 / 1000.0)
    };
    for hwmon in host.list("/sys/class/hwmon").unwrap_or_default() {
        let base = format!("/sys/class/hwmon/{hwmon}");
        if host
            .read(&format!("{base}/name"))
            .is_ok_and(|s| s.trim() == "nvme")
            && host
                .read_link(&format!("{base}/device"))
                .ok()
                .is_some_and(|s| Path::new(&s).file_name().is_some_and(|name| name == ctrl))
            && let Some(temp) = temperature(&base)
        {
            return Val::Ok(temp);
        }
    }
    let base = format!("/sys/class/nvme/{ctrl}");
    for hwmon in host.list(&base).unwrap_or_default() {
        if hwmon.starts_with("hwmon")
            && let Some(temp) = temperature(&format!("{base}/{hwmon}"))
        {
            return Val::Ok(temp);
        }
    }
    Val::na("not supported")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::source::fixture::{FixtureHost, FixtureMeta};
    use std::fs;

    fn put(root: &Path, path: &str, text: &str) {
        let path = root.join("root").join(path.trim_start_matches('/'));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn host(root: &Path) -> FixtureHost {
        FixtureHost::open(
            root,
            &FixtureMeta {
                steps: 2,
                dt_ms: 1000,
                euid: 1000,
                page_size: 4096,
                clock_ticks: 100,
                redacted: true,
                step_dt_ms: Vec::new(),
            },
        )
        .unwrap()
    }

    #[test]
    fn whole_disks_do_not_include_partitions() {
        for name in ["nvme0n1", "nvme12n32", "sda", "sdab", "vdc", "mmcblk0"] {
            assert!(whole_disk(name), "{name}");
        }
        for name in [
            "nvme0n1p1",
            "sda1",
            "vdc2",
            "mmcblk0p1",
            "nvmen1",
            "loop0",
            "sd",
        ] {
            assert!(!whole_disk(name), "{name}");
        }
    }

    #[test]
    fn diskstats_sector_indices_smart_access_and_mounts() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        put(
            root,
            "/proc/diskstats",
            "259 0 nvme0n1 10 11 1000 13 14 15 2000 17 0 19 20\n259 1 nvme0n1p1 10 11 1000 13 14 15 2000 17 0 19 20\n",
        );
        put(root, "/sys/class/hwmon/hwmon23/name", "nvme\n");
        put(root, "/sys/class/hwmon/hwmon23/temp1_input", "43500");
        fs::write(
            root.join("links.json"),
            r#"{"/sys/class/hwmon/hwmon23/device":"../../../nvme/nvme0"}"#,
        )
        .unwrap();
        put(
            root,
            "/proc/mounts",
            "/dev/nvme0n1p2 / ext4 rw 0 0\n/dev/nvme0n1p2 /duplicate ext4 rw 0 0\n/dev/sda1 /data\\040disk xfs rw 0 0\ntmpfs /tmp tmpfs rw 0 0\n",
        );
        fs::write(root.join("statvfs.json"), r#"{"/":{"total_bytes":1000,"avail_bytes":400},"/data disk":{"total_bytes":2000,"avail_bytes":1000}}"#).unwrap();
        put(
            root,
            "/proc/pressure/io",
            "some avg10=0.81 avg60=0.00 avg300=0.00 total=1\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
        );
        let cfg = Config::default();
        let ctx = Ctx {
            now_unix_ms: 0,
            dt_secs: Some(2.0),
            cfg: &cfg,
        };
        let mut collector = DiskCollector::new();
        let first = collector.sample(&host(root), &ctx);
        assert_eq!(first.devices.len(), 1);
        assert_eq!(first.devices[0].read_bytes_per_s, Val::na("warming up"));
        assert_eq!(first.devices[0].smart, Val::na("needs root"));
        assert_eq!(first.devices[0].temp_c, Val::Ok(43.5));
        assert_eq!(
            first.filesystems,
            vec![
                Filesystem {
                    mount: "/".into(),
                    total_bytes: 1000,
                    avail_bytes: 400,
                    used_bytes: 600,
                },
                Filesystem {
                    mount: "/data disk".into(),
                    total_bytes: 2000,
                    avail_bytes: 1000,
                    used_bytes: 1000,
                },
            ]
        );
        assert_eq!(first.io_pressure_some_avg10, Val::Ok(0.81));
        put(
            root,
            "/proc/diskstats",
            "259 0 nvme0n1 999 998 1100 997 996 995 2400 994 0 993 992\n",
        );
        let second = collector.sample(&host(root), &ctx);
        assert_eq!(second.devices[0].read_bytes_per_s, Val::Ok(25_600.0));
        assert_eq!(second.devices[0].write_bytes_per_s, Val::Ok(102_400.0));
    }

    #[test]
    fn filesystem_used_excludes_reserved_blocks_with_legacy_fixture_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        put(root, "/proc/mounts", "/dev/sda1 / ext4 rw 0 0\n");
        let cfg = Config::default();
        let ctx = Ctx {
            now_unix_ms: 0,
            dt_secs: None,
            cfg: &cfg,
        };
        for (json, used) in [
            (
                r#"{"/":{"total_bytes":1000,"avail_bytes":400,"free_bytes":600}}"#,
                400,
            ),
            (r#"{"/":{"total_bytes":1000,"avail_bytes":400}}"#, 600),
        ] {
            fs::write(root.join("statvfs.json"), json).unwrap();
            let disk = DiskCollector::new().sample(&host(root), &ctx);
            assert_eq!(disk.filesystems[0].used_bytes, used);
            assert_eq!(disk.filesystems[0].avail_bytes, 400);
        }
    }

    #[test]
    fn inaccessible_mount_does_not_hide_accessible_mount_of_same_device() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        put(
            root,
            "/proc/mounts",
            "/dev/sda1 /root/private ext4 rw 0 0\n/dev/sda1 /data ext4 rw 0 0\n/dev/sda1 /duplicate ext4 rw 0 0\n",
        );
        fs::write(
            root.join("errors.json"),
            r#"{"statvfs:/root/private":"permission_denied"}"#,
        )
        .unwrap();
        fs::write(
            root.join("statvfs.json"),
            r#"{"/data":{"total_bytes":2000,"avail_bytes":1000},"/duplicate":{"total_bytes":2000,"avail_bytes":1000}}"#,
        )
        .unwrap();
        let cfg = Config::default();
        let ctx = Ctx {
            now_unix_ms: 0,
            dt_secs: None,
            cfg: &cfg,
        };
        let disk = DiskCollector::new().sample(&host(root), &ctx);
        assert_eq!(
            disk.filesystems,
            vec![Filesystem {
                mount: "/data".into(),
                total_bytes: 2000,
                avail_bytes: 1000,
                used_bytes: 1000,
            }]
        );
    }
}

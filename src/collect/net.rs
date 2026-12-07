use std::collections::BTreeMap;
use std::path::Path;

use crate::model::{Net, NetIface, NetLink, Peer, Val};
use crate::source::Host;

use super::{Ctx, rate};

pub struct NetCollector {
    previous: BTreeMap<String, [Option<u64>; 4]>,
}

impl NetCollector {
    pub fn new() -> Self {
        Self {
            previous: BTreeMap::new(),
        }
    }

    pub fn sample(&mut self, host: &dyn Host, ctx: &Ctx) -> Net {
        let mut rdma = BTreeMap::new();
        for dev in host.list("/sys/class/infiniband").unwrap_or_default() {
            let base = format!("/sys/class/infiniband/{dev}");
            let rx = number(host, &format!("{base}/ports/1/counters/port_rcv_data"))
                .and_then(|v| v.checked_mul(4));
            let tx = number(host, &format!("{base}/ports/1/counters/port_xmit_data"))
                .and_then(|v| v.checked_mul(4));
            for iface in host.list(&format!("{base}/device/net")).unwrap_or_default() {
                rdma.insert(iface, (dev.clone(), rx, tx));
            }
        }

        let mut links = Vec::new();
        let mut other = Vec::new();
        let mut next = BTreeMap::new();
        for iface in host.list("/sys/class/net").unwrap_or_default() {
            if iface == "lo"
                || ["docker", "veth", "br-", "lxdbr", "virbr", "cni", "flannel"]
                    .iter()
                    .any(|prefix| iface.starts_with(prefix))
            {
                continue;
            }
            let base = format!("/sys/class/net/{iface}");
            let up = host
                .read(&format!("{base}/operstate"))
                .is_ok_and(|s| s.trim() == "up");
            let driver = host.read_link(&format!("{base}/device/driver")).ok();
            let is_cx7 = driver
                .as_deref()
                .and_then(|s| Path::new(s).file_name())
                .is_some_and(|s| s == "mlx5_core");
            let rdma_info = rdma.get(&iface);
            let current = [
                number(host, &format!("{base}/statistics/rx_bytes")),
                number(host, &format!("{base}/statistics/tx_bytes")),
                rdma_info.and_then(|(_, rx, _)| *rx),
                rdma_info.and_then(|(_, _, tx)| *tx),
            ];
            let previous = self.previous.get(&iface);
            let rates: [Val<f64>; 4] = std::array::from_fn(|i| {
                if !up {
                    Val::na("link down")
                } else {
                    match current[i] {
                        Some(cur) => rate(previous.and_then(|p| p[i]), cur, ctx.dt_secs)
                            .map(Val::Ok)
                            .unwrap_or_else(|| Val::na("warming up")),
                        None => Val::na("not supported"),
                    }
                }
            });
            next.insert(iface.clone(), current);
            let [rx, tx, rdma_rx, rdma_tx] = rates;
            if is_cx7 {
                links.push(NetLink {
                    iface,
                    rdma_dev: rdma_info.map(|(dev, _, _)| dev.clone()),
                    up,
                    speed_mbps: number(host, &format!("{base}/speed"))
                        .and_then(|v| u32::try_from(v).ok())
                        .map(Val::Ok)
                        .unwrap_or_else(|| Val::na("not supported")),
                    rx_bytes_per_s: rx,
                    tx_bytes_per_s: tx,
                    rdma_rx_bytes_per_s: rdma_rx,
                    rdma_tx_bytes_per_s: rdma_tx,
                    errors: number(host, &format!("{base}/statistics/rx_errors"))
                        .unwrap_or(0)
                        .saturating_add(
                            number(host, &format!("{base}/statistics/tx_errors")).unwrap_or(0),
                        ),
                });
            } else {
                let kind = if host.list(&format!("{base}/wireless")).is_ok() {
                    "wifi"
                } else if iface.starts_with("tailscale") {
                    "tailscale"
                } else if host.read_link(&format!("{base}/device")).is_ok() {
                    "ethernet"
                } else {
                    "other"
                };
                other.push(NetIface {
                    iface,
                    kind: kind.into(),
                    up,
                    rx_bytes_per_s: rx,
                    tx_bytes_per_s: tx,
                });
            }
        }
        self.previous = next;
        links.sort_by(|a, b| a.iface.cmp(&b.iface));
        other.sort_by(|a, b| b.up.cmp(&a.up).then_with(|| a.iface.cmp(&b.iface)));
        let peer = host.read("/proc/net/arp").ok().and_then(|arp| {
            arp.lines().skip(1).find_map(|line| {
                let fields: Vec<_> = line.split_whitespace().collect();
                if fields.len() < 6
                    || fields[2] != "0x2"
                    || !links.iter().any(|link| link.up && link.iface == fields[5])
                {
                    return None;
                }
                let ip = fields[0];
                let hostname = host.read("/etc/hosts").ok().and_then(|hosts| {
                    hosts.lines().find_map(|line| {
                        let mut fields = line.split('#').next()?.split_whitespace();
                        (fields.next()? == ip)
                            .then(|| fields.next().map(str::to_owned))
                            .flatten()
                    })
                });
                Some(Peer {
                    iface: fields[5].into(),
                    ip: ip.into(),
                    hostname,
                })
            })
        });
        Net { links, other, peer }
    }
}

impl Default for NetCollector {
    fn default() -> Self {
        Self::new()
    }
}

fn number(host: &dyn Host, path: &str) -> Option<u64> {
    host.read(path).ok()?.trim().parse().ok()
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
            },
        )
        .unwrap()
    }

    #[test]
    fn fabric_rates_down_state_and_arp_peer() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let iface = "/sys/class/net/enp1s0f0np0";
        put(root, &format!("{iface}/operstate"), "up\n");
        put(root, &format!("{iface}/speed"), "200000\n");
        for (name, value) in [
            ("rx_bytes", "100"),
            ("tx_bytes", "200"),
            ("rx_errors", "2"),
            ("tx_errors", "3"),
        ] {
            put(root, &format!("{iface}/statistics/{name}"), value);
        }
        let counters = "/sys/class/infiniband/rocep1s0f0/ports/1/counters";
        put(root, &format!("{counters}/port_rcv_data"), "1000");
        put(root, &format!("{counters}/port_xmit_data"), "2000");
        fs::create_dir_all(
            root.join("root/sys/class/infiniband/rocep1s0f0/device/net/enp1s0f0np0"),
        )
        .unwrap();
        fs::write(
            root.join("links.json"),
            r#"{"/sys/class/net/enp1s0f0np0/device/driver":"/sys/bus/pci/drivers/mlx5_core"}"#,
        )
        .unwrap();
        put(
            root,
            "/proc/net/arp",
            "IP address HW type Flags HW address Mask Device\n192.0.2.3 0x1 0x0 00:00:00:00:00:00 * enp1s0f0np0\n192.0.2.4 0x1 0x2 02:00:00:00:00:01 * enp1s0f0np0\n",
        );
        put(root, "/etc/hosts", "192.0.2.4 peer-200g peer # cable\n");
        let cfg = Config::default();
        let ctx = Ctx {
            now_unix_ms: 0,
            dt_secs: Some(2.0),
            cfg: &cfg,
        };
        let mut collector = NetCollector::new();
        let first = collector.sample(&host(root), &ctx);
        assert_eq!(first.links[0].rx_bytes_per_s, Val::na("warming up"));
        assert_eq!(first.peer.unwrap().hostname.as_deref(), Some("peer-200g"));
        put(root, &format!("{iface}/statistics/rx_bytes"), "300");
        put(root, &format!("{counters}/port_rcv_data"), "1100");
        put(root, &format!("{counters}/port_xmit_data"), "2400");
        let net = collector.sample(&host(root), &ctx);
        assert_eq!(net.links[0].rx_bytes_per_s, Val::Ok(100.0));
        assert_eq!(net.links[0].rdma_rx_bytes_per_s, Val::Ok(200.0));
        assert_eq!(net.links[0].rdma_tx_bytes_per_s, Val::Ok(800.0));
        assert_eq!(net.links[0].errors, 5);
        put(root, &format!("{iface}/operstate"), "down");
        let down = collector.sample(&host(root), &ctx);
        assert_eq!(down.links[0].rx_bytes_per_s, Val::na("link down"));
        assert_eq!(down.links[0].rdma_rx_bytes_per_s, Val::na("link down"));
        assert!(down.peer.is_none());
    }
}

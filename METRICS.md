# Metrics and their limits

This describes the collectors and display in `src/model.rs`, `src/collect/`,
`src/source/{real,nvml}.rs`, `src/sampler.rs`, and `src/ui/panels/`.
Sections follow screen order. Some values are JSON-only or appear only in the
`t` thermal/SMART overlay. Narrow terminals hide or truncate information; that
does not remove it from the snapshot.

## Reading the tables

- JSON paths are relative to the root of `gracetop --json`; `[]` means an array
  element. A measured `Val<T>` is serialized directly. An unknown value is
  `{"unavailable":"reason"}`; the normal display usually abbreviates this to
  `n/a`. Tables give the reason even where the screen does not show it.
- An optional value is `null` when absent, not an unavailable object. Collections
  can be empty when discovery fails. Plain numeric fields cannot express
  unavailability; their zero fallbacks are identified below.
- File paths are live Linux paths. `{pid}`, `{id}`, `{iface}`, `{dev}`, `{ctrl}`,
  `{zone}`, `{hwmon}` and `{n}` denote discovered identifiers, not fixed indices.
- `/proc/meminfo` and process-status `kB` values are multiplied by 1024. JSON
  stores bytes; the TUI uses binary KiB/MiB/GiB/TiB, rounded for display. Rates
  use the same binary units per second. Signed residuals retain their sign.
- Unless stated otherwise, a counter rate is `(current - previous) / dt`, where
  `dt` is elapsed seconds between sampler ticks (measured `step_dt_ms` for the
  current replay step, or `dt_ms` for older fixtures). No previous counter, a
  reset/decrease, or missing/nonpositive `dt`
  gives `"warming up"`. A readable unchanged counter gives zero.
- **I/O error text** below means the exact `error.to_string()` returned by the
  operating system or source; it can vary by host and includes permission errors.
  `"not supported"` often also means missing or malformed input, not a proven
  hardware limitation. Missing observations must not be interpreted as healthy.
  The recording codec preserves `Interrupted` errors as `interrupted` for replay.
- Reads are sequential, not an atomic host-wide snapshot. GPU accounting and
  host counters can change between reads.

The `h` help overlay's **missing data** section lists currently unavailable
metrics with known remedies. See [README › Optional data sources](README.md#optional-data-sources)
for manual setup and its privilege/security implications; gracetop never installs
or configures those sources itself.

## Header and snapshot envelope

| Shown name | JSON path | Source, calculation and units | Missing behavior |
| --- | --- | --- | --- |
| JSON schema (JSON-only) | `schema_version` | `model::SCHEMA_VERSION`, currently `1` | Always present. |
| Sample time (JSON-only) | `taken_unix_ms` | Live: `SystemTime::now()` at tick start, milliseconds since Unix epoch. Replay: first sample seeded from wall time, later samples advance a virtual clock by recorded `step_dt_ms` (legacy fallback `dt_ms`), independent of TUI interval or delays | Pre-epoch wall clock falls back to `0`; wall time capped to `u64`, virtual increments saturate. Replay wrap resets the clock and collectors. This is not each collector's individual read time. |
| Refresh `…ms` | `interval_ms` | Effective configuration/CLI interval, milliseconds | Default `1000`; configured interval must be 100–60000. TUI changes are clamped to that range. Not the measured sampling duration. |
| Hostname | `header.hostname` | `/proc/sys/kernel/hostname`, trimmed | `"unknown"` if missing/empty. |
| Model | `header.model` | `/sys/class/dmi/id/product_name`, fallback `product_family`; underscores replaced with spaces | `"not supported"` if neither is readable/nonempty. No serial-number source is used. |
| `GB10` / `NVIDIA` / `no GPU` | `header.platform` | NVML device names: any contains `GB10` → `gb10`; otherwise a nonempty device list → `other_nvidia`. With no NVML devices, a readable `/sys/bus/pci/devices/*/vendor` equal to `0x10de` → `other_nvidia`; otherwise `no_nvidia`. DMI model names are not used to classify GPUs. | `no_nvidia` means no positive NVML/PCI evidence, not proof no GPU is installed: missing or unreadable PCI entries cannot establish its presence. PCI fallback establishes NVIDIA hardware, not its exact GPU model. |
| `drv` | `header.driver_version` | NVML `sys_driver_version()` | `"NVML unavailable"` if call/init fails. |
| `CUDA` | `header.cuda_version` | NVML `sys_cuda_driver_version()` integer `v`, shown as `v/1000`.`(v%1000)/10` | `"NVML unavailable"` if call/init fails. Driver CUDA compatibility version, not an installed toolkit or engine build version. |
| Kernel | `header.kernel` | `/proc/sys/kernel/osrelease`, trimmed | `"unknown"` if missing/empty. |
| `up …d …h` | `header.uptime_secs` | First `/proc/uptime` value, truncated to whole seconds; days = seconds/86400, hours = seconds/3600 modulo 24 | `0` for unreadable/invalid/nonfinite/negative input. Not gracetop session duration. |
| `self …%` | `header.self_cpu_pct` | `/proc/self/stat` fields 14+15 (`utime+stime`): delta / `sysconf(_SC_CLK_TCK)` / dt ×100 | `"warming up"` for no valid delta; `"not supported"` for missing/malformed stat or zero clock-tick frequency. One fully busy core is 100%. |
| `self` memory | `header.self_rss_bytes` | `/proc/self/status` `VmRSS` ×1024 | `"not supported"` for missing/malformed/overflowing input. Resident host memory of gracetop, not peak memory. |
| `[root]` | `header.is_root` | `geteuid() == 0` | Always a boolean. It does not guarantee every source is permitted. |

## Alerts and thresholds

`alerts[]` contains `level` (`crit`, `warn`, `ok`), `source`, and `message`.
These are derived observations, not additional sensor measurements. The sampler
sorts critical alerts before warnings, preserving collection order within a
level: memory, GPU, thermal, process. Alerts appear as tabs on the affected panel's
border, not a separate alert line; screen space can hide alerts still in JSON.
`memory.level` and `thermal.level` are their respective derived panel levels.

Configuration keys and defaults come from `src/config.rs`. Comparisons below
are exact: `>` and `<` are strict; `>=` is inclusive.

| Observation / level | Condition | Config keys and defaults |
| --- | --- | --- |
| Memory critical: `memory pressure: PSI full …% (10s)` | full avg10 > threshold | `mem_crit_psi_full_avg10 = 5.0` percent |
| Memory critical: `memory low: … available` | MemAvailable < threshold | `mem_crit_available_bytes = 4294967296` (4 GiB) |
| Memory warning: `memory pressure: PSI some …% (10s)` | some avg10 > threshold | `mem_warn_psi_some_avg10 = 10.0` percent |
| Memory warning: `swapping in …` | swap-in bytes/s > 0 | Fixed zero threshold; no config key |
| Memory warning: `memory low: … available` | MemAvailable < fraction × MemTotal | `mem_warn_available_frac = 0.10` |
| GPU `GPU{i} slowed: … at …% util` | util >= threshold AND an active slowdown bit | `throttle_min_util_pct = 50` percent |
| GPU warning: `GPU{i} clock low under load: …/… MHz at …% util for …s, no reason reported` | util >= threshold AND SM clock < fraction × max AND no slowdown bit, continuously for threshold seconds | `stuck_min_util_pct = 80`, `stuck_clock_frac = 0.40`, `stuck_secs = 30` |
| Process warning / `loading copy?` | Known GPU bytes > 0 AND RssAnon > fraction × GPU bytes AND RssAnon > byte threshold AND RssAnon grew within the last 60 s of summed tick intervals, not wall-clock time (rose ≥ 64 MiB above its mark; the mark resets at each growth and follows RssAnon down; a first sighting is not growth) | `double_copy_frac = 0.25`, `double_copy_min_bytes = 4294967296` (4 GiB); 64 MiB and 60 s are fixed |
| Thermal critical | Hottest collected sensor >= lowest critical trip − 5 °C | Fixed; no config key |
| Thermal warning | Otherwise hottest >= lowest critical trip − 15 °C | Fixed; no config key |
| SMART warning marker | critical_warning != 0 OR media_errors > 0 OR percentage_used >= 100 | Fixed; display marker, not an `alerts[]` entry |

Only the first matching memory rule in the table is emitted per tick. No memory
alert is emitted when MemTotal is missing. Unknown inputs do not satisfy a rule.
The swap-out rate alone does not trigger an alert.

GPU slowdown bits are `sw_power_cap` (0x4), `hw_slowdown` (0x8),
`sw_thermal` (0x20), `hw_thermal` (0x40), and `hw_power_brake` (0x80).
Any of the latter four makes the throttle alert critical; power cap alone is a
warning. `gpu_idle`, `app_clocks`, `sync_boost`, `display_clocks`, and unknown
bits alone do not trigger it. An idle power-cap bit is **not** a throttle alert.

The stuck-clock timer needs known utilization, current/max clock, reason bits,
and finite positive elapsed time. Any failed condition resets it. Reported
seconds are the accumulated qualifying intervals rounded down. “No reason
reported” actually means **no slowdown-mask bit**, not that every reason bit is
zero. This is an observation, **not a diagnosis** of a driver, cooling, power,
or hardware fault. Likewise, “loading copy?” does not prove waste or a leak.

Other collection settings: `interval_ms = 1000`, `engine_ports = []`,
`engine_probe_timeout_ms = 200`, `engine_period_ms = 5000`. The default engine
ports are 8000, 11434, 8080, 30000, 8188, 1234, 8355, 8123, 9931, and 13305.
Thermal, busy-core, SMART and residual thresholds are not configurable. Only `interval_ms` has explicit range
validation in `Config::load`; other threshold values are accepted as supplied.

## Memory

### Physical-pool ledger

All meminfo inputs below are read from `/proc/meminfo`. Define `B(key)` as the
parsed first integer multiplied by 1024, or zero if missing, invalid, or the
multiplication overflows. Addition/subtraction of unsigned ledger components is
saturating where specified. The byte ledger is authoritative; the bar and text
are rounded views.

| Shown name | JSON path | Exact source / formula | Missing behavior and limits |
| --- | --- | --- | --- |
| `MEMORY … unified` | `memory.total_bytes` | `B(MemTotal)` | `0` if missing/invalid. This title is used even on non-GB10 hosts. |
| `GPU alloc` / `GPU alloc*` | `memory.ledger.gpu_bytes` | NVML known process allocation sizes, deduplicated by PID using maximum within each unified device, then summed across unified devices | NVML failure → its error (init uses `"NVML unavailable: {error}"`); no unified device → `"no unified-memory GPU"`. Failed device process queries and unknown sizes leave a partial known sum with coverage flagged, possibly zero. `*` marks incomplete coverage; narrow cells shorten the label to `GPU` / `GPU*` to retain the value. |
| `anon` | `memory.ledger.apps_bytes` | `B(AnonPages)` | Missing input counts as zero. Anonymous host pages, not the sum of process RSS; the JSON key remains `apps_bytes`. |
| `shm` | `memory.ledger.shm_bytes` | `B(Shmem)` | Missing input counts as zero. |
| `kernel` | `memory.ledger.kernel_bytes` | Saturating sum of `B(SUnreclaim) + B(KernelStack) + B(ShadowCallStack) + B(PageTables) + B(SecPageTables) + B(Percpu)` | Each absent field counts as zero. Not every allocation owned by the kernel. |
| `cache` | `memory.ledger.cache_bytes` | `sat_sub(sat_add(sat_add(B(Buffers), B(Cached)), B(SReclaimable)), B(Shmem))` | Missing fields count as zero. Equivalent to Buffers + Cached + SReclaimable − Shmem on ordinary inputs; subtraction floors at zero. Not all guaranteed reclaimable immediately. |
| `unused` | `memory.ledger.free_bytes` | `B(MemFree)` | Missing input counts as zero. Already free host pages, not MemAvailable; the JSON key remains `free_bytes`. Legend label/value use the same readable text style as the other three legend cells, not the dark free-segment fill. |
| `unaccounted` | `memory.ledger.unaccounted_bytes` | `MemTotal − known_GPU − anon − shm − kernel − cache − unused`, evaluated in signed wide arithmetic then stored as `i64`; unavailable GPU contributes no amount to subtraction | **Never clamped; can be negative.** Negative means overlap/inconsistent observations, not negative physical memory. Positive is not automatically “OS” or “CPU” memory. |

The segments **plus signed unaccounted sum to MemTotal**. If GPU measurement is
unavailable, omit its unknown amount from this arithmetic; the residual includes
whatever the other measured terms do not explain. On missing/invalid MemTotal,
the implementation sets total and every ledger numeric term, including GPU, to
zero and emits no memory alert; the coverage object remains attached. This is
an explicit fallback, not a successful measurement of an empty machine.

The bar apportions integer cells by largest remainder over positive terms;
negative unaccounted draws no cells. For a negative residual the positive terms
exceed MemTotal and are rescaled to the bar width. The signed legend still shows
the overlap; the bar is not proof that every segment is disjoint.

The residual bar segment (`?`) and `?unaccounted` text use neutral theme
inactive/graph-text styling, not an alert color. An absolute residual above
MemTotal/20 (5%) makes the text bold; this alone creates no alert or
`memory.level` change.

On GB10, the CUDA allocations used here are **not included in process RSS,
Shmem, or cgroup memory accounting** in the observed platform behavior. Reading
RSS or `memory.stat` alone misses them. This is why NVML per-process sizes are
used rather than `GPUActive`/`GPUReclaim`, dedicated-VRAM totals, or a residual
labelled “GPU”. It is not a universal claim about every CUDA allocation mode or
all NVIDIA architectures.

### GPU coverage

The label `(NVML N/M procs)` or `(partial: …)` comes from
`memory.ledger.gpu_coverage`:

| JSON path | Meaning / source | Missing behavior |
| --- | --- | --- |
| `memory.ledger.gpu_coverage.visible_procs` | Distinct NVML-reported PIDs across all devices whose merged size is known | Zero on failed device enumeration. Counts sizes, not readable `/proc` rows. |
| `memory.ledger.gpu_coverage.total_procs` | Distinct PIDs returned by successful device process queries, not the number of raw compute/graphics entries | Zero on failed enumeration; cannot count processes hidden by a failed query. |
| `memory.ledger.gpu_coverage.complete` | No recorded device process-query error and no returned process with an unknown size | False for enumeration failure; not a guarantee NVML sees all physical consumers. |
| `memory.ledger.gpu_coverage.note` | First `"process query failed on GPU{i}: {error}"`, otherwise `"{n} processes report no size"`; enumeration failure uses its error | `null` when neither condition exists. |

A PID appearing in both compute and graphics lists is counted once. Any unknown
size encountered makes that PID's process-row GPU amount unknown; a device's
known-size sum can still include a known duplicate. Coverage spans all GPUs,
whereas the RAM ledger GPU term includes only unified devices. The NVML adapter
requires both compute and graphics queries to succeed; either failure discards
that device's process list and marks coverage incomplete.

### Headroom, fragmentation, swap and pressure

| Shown name | JSON path | Source / formula / units | Unavailability / fallback |
| --- | --- | --- | --- |
| `available` | `memory.available_bytes` | `/proc/meminfo` MemAvailable ×1024 | Missing/invalid/overflow → `"not supported"`; file failure → I/O error text. |
| `free ≥4M` amount (threshold varies with page size) | `memory.large_free_bytes` | `/proc/buddyinfo`: sum over every node/zone and orders >= 10 of `count[order] × page_size × 2^order`, bytes | Empty/malformed/incomplete orders or arithmetic overflow → `"not supported"`; read failure → I/O error text. |
| `≥…` block size | `memory.large_block_bytes` | `sysconf(_SC_PAGESIZE) × 2^10` bytes (4 MiB for 4 KiB pages); displayed dynamically as `free ≥{size}` | Plain number; multiplication overflow → `0`. |
| `session low` | `memory.lowest_available.bytes`, `memory.lowest_available.at_unix_ms` | Minimum successfully read MemAvailable since collector start; timestamp of the first sample reaching that minimum, milliseconds since Unix epoch | Whole object `"not supported"` until first valid reading. Retains an earlier minimum through read failures. Local HH:MM:SS when it fits, HH:MM at narrower widths (`n/a` on conversion failure); the optional low-water field can be omitted if space runs out. Replay uses the virtual sample clock. |
| `swap used/total` | `memory.swap_used_bytes`, `memory.swap_total_bytes` | `B(SwapTotal) − B(SwapFree)` with saturating subtraction; total = `B(SwapTotal)` | Missing fields count as zero. Swap is never added to available or ledger free. When used >0, the header tab is `PSI some …% full …% · swap {used}/{total} ▲{in} ▼{out}`, with compact binary occupancy values before the rates and no duplicate occupancy detail below. At zero used, the header remains `PSI some …% full …% · swap ▲{in} ▼{out}` and optional ` · swap {used}/{total}` detail remains width-dependent. The tab can still fall back to PSI alone when space is tight. |
| `PSI some …%` | `memory.pressure.some_avg10` | `/proc/pressure/memory` `some avg10`, percent over the kernel's 10-second window | Missing/invalid/nonfinite/outside 0–100 → `"not supported"`; read failure → I/O error text. |
| `full …%` | `memory.pressure.full_avg10` | Same file, `full avg10`, percent | Same as some. |
| `swap in` / `out` | `memory.pressure.swap_in_bytes_per_s`, `memory.pressure.swap_out_bytes_per_s` | `/proc/vmstat` delta `pswpin` / `pswpout` × page size / dt, bytes/s | Missing counter → `"not supported"`; rate unavailable → `"warming up"`; file failure → I/O error text. |
| Major faults (JSON-only) | `memory.pressure.major_faults_per_s` | `/proc/vmstat` delta `pgmajfault` / dt, faults/s | Same missing/rate/read behavior as swap. |
| `OOM kills` (shown only >0) | `memory.pressure.oom_kills_since_start` | `/proc/vmstat` `oom_kill` minus first successfully parsed baseline | Missing counter or counter below baseline → `"not supported"`; file failure → I/O error text. Zero at first successful baseline, not an all-time zero. |
| Memory border/alert level | `memory.level` | First matching rule in Alerts and thresholds | `ok` if no rule matches, including when measurements needed for a rule are unavailable. |

MemAvailable estimates host headroom after reclaim; it overlaps free and cache,
so it is **not a ledger segment**. Large free blocks report already free buddy
blocks, not reclaimable pages, the largest CUDA allocation, or a CUDA allocation
guarantee. Fragmentation and allocator/driver constraints can prevent an
allocation even while host `available` looks sufficient.

[NVIDIA's DGX Spark known issues](https://docs.nvidia.com/dgx/dgx-spark/known-issues.html)
explain that UMA shares CPU/GPU DRAM, dedicated framebuffer memory reporting is
unsupported, and `cudaMemGetInfo` does not count DRAM potentially reclaimed via
swap. Thus available/reclaimable host memory can exceed what CUDA reports as
immediately available; neither that report nor this headroom line promises a
particular allocation will succeed. NVIDIA's page discusses a different estimate
including swap; **gracetop deliberately does not add free swap to headroom** and
never flushes caches or changes settings.

PSI is already **percent**: `0.81` is **0.81%**, not 81%. `some` reflects time
with at least some tasks stalled; `full` reflects time all non-idle tasks were
stalled on that resource. Neither is memory occupancy, a fault count, or CPU
utilization. Major faults do not exclusively mean swap-ins.

## GPU

For each row below, `D` means `gpu.devices[]`. These are the exact
`nvml-wrapper` calls in `src/source/nvml.rs` (backed by NVML). If loading/init
fails, `gpu.devices` is unavailable with `"NVML unavailable: {error}"`. Failed
`device_count()` or `device_by_index()` makes the entire collection unavailable
with the NVML error text. Fixture replay without valid NVML data uses
`"fixture has no nvml.json"`. An empty successful list is displayed as “no GPU
devices”. Other field failures generally discard the underlying NVML error and
become `"not supported"`.

| Shown name | JSON path | Exact call / formula / units | Missing behavior / does not mean |
| --- | --- | --- | --- |
| `GPU{i}` | `D.index` | `device_by_index(index)` enumeration index | No per-field unavailable state. Not a permanent hardware identity. |
| Device name | `D.name` | `Device::name()` | Fallback `"NVIDIA GPU"`. |
| `unified` | `D.unified` | `Device::memory_info()` returned `NotSupported` (no total and no other memory-query error in the raw source) | Boolean; unsupported framebuffer reporting is treated as UMA, not an independent architecture probe. Other memory-query errors do not imply UMA. |
| `VRAM used/total` (text, not a gauge) | `D.vram_used_bytes`, `D.vram_total_bytes` | `Device::memory_info().used`, `.total`, bytes | Both `"unified memory"` for UMA; other query failures retain NVML error text; otherwise missing field → `"not supported"`. Dedicated VRAM only; not GB10 system RAM. |
| Utilization `%` | `D.util_pct` | `Device::utilization_rates().gpu`, percent | `"not supported"` if unavailable. GPU activity, not occupancy, memory fullness, or throughput. |
| Current/max `MHz` | `D.sm_clock_mhz`, `D.sm_clock_max_mhz` | `Device::clock_info(Clock::SM)`, `max_clock_info(Clock::SM)`, MHz | `"not supported"`. Max is the reported maximum, not a promise of sustained clocks. |
| `P…` | `D.pstate` | `Device::performance_state()`, P0–P15 mapped to integers 0–15 | Unknown/failed → `"not supported"`. Not a utilization percentage. |
| `°C` | `D.temp_c` | `Device::temperature(TemperatureSensor::Gpu)`, degrees Celsius | `"not supported"`. Independent from thermal-zone `TGPU`. |
| `GPU … W` | `D.power_w` | `Device::power_usage()` milliwatts /1000 | `"not supported"`. **GPU-only, not total system/wall power.** |
| Energy (JSON-only) | `D.energy_j` | `Device::total_energy_consumption()` millijoules /1000 | `"not supported"`. Joules since driver load, not since gracetop started and not a system energy meter. |
| Clock-event names | `D.throttle_reasons` | `Device::current_throttle_reasons().bits()` decoded using `source::THROTTLE_NAMES`; unknown bits each become `0x…` | `"not supported"`; no active reasons → `[]`. `gpu_idle` is hidden from the normal details line. A reason alone is not an alert; see thresholds. |
| `alloc` | `D.alloc_bytes` | Successful `running_compute_processes()` and `running_graphics_processes()` results; per PID maximum known size within device, summed, bytes | Either query error → NVML error text; unknown sizes are omitted from sum; empty successful list → `0`. Not all device memory, reserved memory, or exclusive physical ownership. |

Power rails shown alongside GPU power are `thermal.power_rails[]`, not NVML
measurements. Their sources and labels are in Thermal below. Do not add them to
GPU power without knowing whether rails overlap.

## CPU

The CPU box shows cluster labels and per-core histories, with a blank line
between groups (X925/A725 on GB10) when a spare row permits. It drops that gap
when short; at least two remaining rows hold a total-CPU history graph using the
CPU gradient and configured graph symbols. Compact layouts replace core rows
with cluster meters.

| Shown name | JSON path | Source / formula / units | Unavailability / limits |
| --- | --- | --- | --- |
| `CPU …%` | `cpu.total_pct` | Aggregate `cpu` line of `/proc/stat`: busy = user+nice+system+irq+softirq+steal; total = busy+idle+iowait; 100×delta busy/delta total | Read failure → I/O error text; missing aggregate → `"not supported"`; first delta/reset/zero delta/invalid delta → `"warming up"`. This is 0–100% of all CPUs; process JSON uses a per-core scale, while process TUI defaults to the whole-CPU scale. |
| `C{id}` | `cpu.cores[].id` | Numeric suffix of `cpuN` in `/proc/stat` | Missing/malformed core line omitted. |
| Core kind (JSON, cluster label) | `cpu.cores[].kind`, `cpu.clusters[].kind` | `/sys/devices/system/cpu/cpu{id}/regs/identification/midr_el1`: `(MIDR >> 4) & 0xfff`; 0xd85 → X925; 0xd87 → A725; otherwise `part 0xNNN` | Missing/invalid MIDR → `cpu`. Core numbers are not used to infer kind. |
| Per-core bar `%` | `cpu.cores[].busy_pct` | Same `/proc/stat` delta formula, per `cpuN` | `"warming up"` until valid delta. Five display cells round and clamp the known percent to 0–100. |
| Core frequency (JSON-only) | `cpu.cores[].freq_mhz` | `/sys/devices/system/cpu/cpu{id}/cpufreq/cpuinfo_avg_freq`, integer kHz /1000; use `scaling_cur_freq` only when the average-frequency file is absent | For either source, WouldBlock/EAGAIN, TimedOut or Interrupted → `"idle"`; PermissionDenied → `"needs root"`; other read errors → I/O error text. An absent fallback file or malformed/overflowing contents → `"not supported"`. Only absence of the average-frequency file selects fallback; other errors do not. The fallback is a requested frequency, not a measured average. |
| `perf` / `eff` | `cpu.clusters[].perf` | True only for kind `X925` | False also includes generic/unknown kinds, not a verified efficiency-core classification. |
| Cluster membership (JSON-only) | `cpu.clusters[].core_ids` | IDs grouped by identical core kind | Empty core discovery → empty clusters. Clusters ordered perf first, then kind alphabetically. |
| Cluster `%` | `cpu.clusters[].busy_pct` | Arithmetic mean of member busy percentages that are available | No known members → `"warming up"`. Not sum of core percentages. |
| Cluster `avg … MHz` | `cpu.clusters[].avg_freq_mhz` | Integer arithmetic mean of available member `freq_mhz` values only, excluding idle/unavailable cores | No measured members → `"idle"` only when every member reason is `"idle"`; otherwise retains the first non-idle reason. TUI shows `avg idle` for the idle reason, `avg n/a` otherwise. On kernels without `cpuinfo_avg_freq`, the mean includes requested-frequency fallbacks. |
| Measured-core count / `(n/m)` | `cpu.clusters[].freq_cores` | Number of members with available `freq_mhz`; denominator is `core_ids.len()` | Zero if no member frequency is available. A partial cluster displays `avg N (n/m) / max M MHz`; a fully measured cluster omits the count. When the line is too narrow, `/ max M` is dropped first (`avg N (n/m) MHz`). Includes requested-frequency fallbacks when the average-frequency file is absent. |
| Cluster `max … MHz` | `cpu.clusters[].max_freq_mhz` | Maximum successfully read `cpuinfo_max_freq` /1000 across members | None → `"not supported"`. Not the fastest currently observed member. |
| `load` 1 / 5 / 15 minutes | `cpu.load_avg[0]`, `[1]`, `[2]` | First three `/proc/loadavg` numbers | Each missing/invalid/nonfinite/negative value defaults to `0`. Runnable/uninterruptible task load, not percent and not normalized by CPU count. |
| `busy≥95% n` (bottom tab, only when n >0) | `cpu.pinned_cores` | Number of cores whose known busy percent >=95 | Unknown busy values not counted; failed `/proc/stat` yields `0` and empty core/cluster arrays. Not a CPU-affinity count; JSON key is unchanged. |

Guest and guest_nice are not added again: Linux includes them in user/nice.
Iowait is included in total but not busy. CPU busy is scheduler time, not work
completed, frequency efficiency, or an application bottleneck diagnosis.

## Net

Discovery enumerates `/sys/class/net`, skipping `lo` and prefixes `docker`,
`veth`, `br-`, `lxdbr`, `virbr`, `cni`, and `flannel`. An interface whose
`device/driver` symlink basename is `mlx5_core` goes in `net.links[]` (the CX7
rows); other interfaces go in `net.other[]`. This is a driver-based grouping,
not a PCI product-ID check. Discovery failure can leave arrays empty.

| Shown name | JSON path | Exact source / formula / units | Missing behavior / limits |
| --- | --- | --- | --- |
| Interface | `net.links[].iface`, `net.other[].iface` | Entry name under `/sys/class/net` | Discovery failures omit entries. |
| RDMA device (JSON-only) | `net.links[].rdma_dev` | Enumerate `/sys/class/infiniband/{dev}/ports/{port}` and map interfaces through each port's `gid_attrs/ndevs/{index}`; when no GID mapping exists, fall back to `device/net` only for one port and one interface | `null` if no mapping. Counter reads use the mapped port, not a fixed port number. |
| `up` / `down` | `net.links[].up`, `net.other[].up` | `/sys/class/net/{iface}/operstate` equals `up`, or equals `unknown` with the administrative-UP bit (`0x1`) set in hexadecimal `{iface}/flags` | Read/parse failure or other states yield false. Administrative UP on an `unknown` interface does not prove carrier or peer reachability. |
| Link `…G` | `net.links[].speed_mbps` | `/sys/class/net/{iface}/speed`, unsigned Mbps; display integer divides by 1000 | Missing/negative/invalid/overflow → `"not supported"`. Nominal link speed, not observed throughput; displayed G is decimal gigabits/s. |
| `eth ↓` / `↑`, other-interface `↓` / `↑` | `net.links[].rx_bytes_per_s`, `.tx_bytes_per_s`; `net.other[].rx_bytes_per_s`, `.tx_bytes_per_s` | Delta `/sys/class/net/{iface}/statistics/rx_bytes`, `tx_bytes` / dt, bytes/s | Down → `"link down"`; unreadable/invalid counter → `"not supported"`; absent valid delta → `"warming up"`. |
| `rdma ↓` / `↑` | `net.links[].rdma_rx_bytes_per_s`, `.rdma_tx_bytes_per_s` | Delta `/sys/class/infiniband/{dev}/ports/{port}/counters/port_rcv_data`, `port_xmit_data` ×4 / dt, bytes/s, using the interface-to-port mapping above | Same down/unsupported/warming reasons. Missing mapping or multiplication overflow is unsupported. |
| Errors (JSON-only) | `net.links[].errors` | Saturating sum of `/sys/class/net/{iface}/statistics/rx_errors` + `tx_errors`, cumulative counts | Each unreadable/invalid counter contributes zero. No RDMA error counters are included. |
| Other interface kind (JSON-only) | `net.other[].kind` | Readable `{iface}/wireless` directory → `wifi`; otherwise name starts tailscale → `tailscale`; device symlink readable → `ethernet`; otherwise `other` | A discovery heuristic; not a throughput measurement. |
| `peer … via …` | `net.peer.iface`, `net.peer.ip`, `net.peer.hostname` | First `/proc/net/arp` entry with the completed bit (`flags & 0x2 != 0`) on an up `net.links[]` interface; name from first matching IP line in `/etc/hosts` | Whole `net.peer` is `null` if none; hostname can be `null`. Other ARP flag bits are allowed. No DNS, LLDP, remote polling or peer utilization measurement. |

**RDMA bytes and netdev bytes are different counter domains.** RDMA traffic can
be large while netdev traffic is small. Do not add them as if disjoint or use a
netdev-only zero to conclude the fabric is idle. Counter rates are local
interface observations, not application payload goodput. Other-interface totals
can count tunnel traffic alongside underlying traffic.

The NET text shows both `rdma` and `eth` RX/TX rates at inner widths ≥44 cells
when they fit. Narrower views select RDMA independently for RX and TX when
known, otherwise netdev. Rows can expand onto two lines when height permits.
Only an overwide compact same-source link line drops its trailing `rdma`/`eth`
source words before falling back to dropping nominal speed. Mixed-source and
dual-domain lines retain their source labels.
When active (up) links or interfaces are omitted for lack of rows, the last
visible line ends with ` +N more` (N omitted active interfaces; down ports are
not counted) if it fits; otherwise that line is replaced by `+N more`.
JSON retains both domains regardless of the selected text or graph view.

Graph labels `▼ …/s` and `▲ …/s` show the newest retained fabric RX/TX history
sample, not the autoscale ceiling. With no CX7 links, the single `▼` graph and
label use combined RX+TX over other interfaces instead. Graphs still scale to
their visible history maximum. Empty histories label `n/a`; skipped unknown
samples can leave a label showing an earlier valid sample rather than this tick.

## Disk

Whole disks are selected from `/proc/diskstats`: `nvme<digits>n<digits>`,
`sd<letters>`, `vd<letters>`, or `mmcblk<digits>` (lowercase letters).
Partitions, loop devices, and other device names are excluded. Read/parse failure
can leave `disk.devices` empty; absence is not zero I/O.

| Shown name | JSON path | Exact source / formula / units | Unavailability / limits |
| --- | --- | --- | --- |
| Disk name | `disk.devices[].name` | `/proc/diskstats` field 3 | Malformed/unsupported rows omitted. |
| `r` / `w` | `disk.devices[].read_bytes_per_s`, `.write_bytes_per_s` | Whitespace-split fields at indices 5 and 9 (zero-based), sectors read/written ×512, then counter delta /dt | `"warming up"` until valid delta. Malformed/overflowing sector counts omit device. Sector accounting always uses 512 bytes, not device logical block size. Not IOPS or latency. |
| Disk `°C` | `disk.devices[].temp_c` | NVMe controller from disk name; `/sys/class/hwmon/{hwmon}/temp1_input` /1000 when `name=nvme` and `device` symlink basename equals controller; fallback `/sys/class/nvme/{ctrl}/{hwmon*}/temp1_input` | No readable matching value, or non-NVMe → `"not supported"`. |
| Filesystem mount | `disk.filesystems[].mount` | `/proc/mounts`, one entry per distinct device for ext4/xfs/btrfs/zfs/f2fs/vfat/exfat; standard mount escapes decoded | Failed `statvfs` omits row; sorted by mount; normal panel shows as many filesystems as fit after disk rows. |
| Filesystem total | `disk.filesystems[].total_bytes` | `statvfs(mount).f_blocks × f_frsize`, saturating multiplication, bytes | Whole row omitted on failure. |
| Filesystem available (JSON-only) | `disk.filesystems[].avail_bytes` | `statvfs(mount).f_bavail × f_frsize`, saturating multiplication, bytes | Available to unprivileged users, not all free blocks; excludes reserved space. Whole row omitted on failure. |
| Filesystem `used/total` and meter | `disk.filesystems[].used_bytes` | Saturating total − (`statvfs(mount).f_bfree × f_frsize`), like `df` Used; meter = used/total | Reserved free blocks are not counted as used. Sources without `f_bfree` (older fixtures) fall back to total−available, which includes reserved space. Not sum of file lengths; meter fraction is zero if total is zero. |
| `io PSI …%` | `disk.io_pressure_some_avg10` | `/proc/pressure/io` `some avg10`, percent | Missing/invalid/nonfinite/negative → `"not supported"` (no upper-bound check here). Stall time, not disk utilization or transfer rate. |

### SMART (`t` for full details)

`disk.devices[].smart` requires effective UID 0; otherwise the whole object is
`{"unavailable":"needs root"}`. Non-NVMe disks use `"not supported"`.
With root, gracetop opens `/dev/{ctrl}` read-only and issues
`NVME_IOCTL_ADMIN_CMD` (0xC0484E41), opcode 0x02, GET LOG PAGE 0x02,
namespace 0xffffffff, 512-byte buffer. Failure becomes I/O error text or
`"NVMe status {result}"`; no privilege elevation is attempted.

| Shown name | JSON path under `disk.devices[].smart` | Source / units / limits |
| --- | --- | --- |
| `warning 0x…` | `critical_warning` | Log byte 0, raw warning bit mask. |
| `used …%` | `percentage_used` | Log byte 5, vendor endurance-used estimate, not filesystem fullness; can exceed 100. |
| `spare …%` | `available_spare_pct` | Log byte 3, percentage of available spare capacity. |
| `media errors` | `media_errors` | Little-endian bytes 160–167, low 64 bits of the log's media/data-integrity error count. |

“SMART ok” means only the display rule in the alert table did not flag these
fields. It is not a complete drive-health assessment or a failure prediction.

## Thermal

Readable thermal-zone `temp` and hwmon `temp{n}_input` temperatures are polled
each sampler tick; NVMe temperatures have no separate slower polling interval.
Sensor-file reads share a host-layer, path-keyed read-error backoff across all
collectors, including thermal and disk. It covers `/sys/class/hwmon/` paths
ending in `_input`, `/sys/class/thermal/thermal_zone*/temp`, and
`/sys/class/nvme/` paths containing `/hwmon` and ending in `_input` (the NVMe
hwmon fallback). An I/O error delays the next underlying read for 60 seconds
(`FAILED_SENSOR_RETRY_MS = 60_000`), returning the saved error kind during
backoff. Deadlines use monotonic elapsed sampler time, measured with `Instant`
live and advanced by recorded tick intervals in replay, not wall-clock time.
A successful read clears the path's backoff entry; replay wrap or a source
change resets the backoff and elapsed clock.
Within each tick, those same sensor paths share a memoized result, including
errors: thermal and disk therefore read a shared NVMe temperature path at most
once that tick. The memo is discarded before the next tick; other paths pass
through unchanged. Failed or unparsable temperatures are listed in
`thermal.unreadable_sensors`, including during read-error backoff. Parse
failures after a successful read do not trigger backoff.

| Shown name | JSON path | Exact source / formula / units | Missing behavior / limits |
| --- | --- | --- | --- |
| `hottest`, TGPU, TSOC, `nvme …`, `mlx5 asic`; full overlay sensor list | `thermal.sensors[].name`, `.temp_c` | Thermal zones `/sys/class/thermal/{thermal_zone*}/temp` /1000 °C; name = last dot-separated part of `device/path`, fallback `type`. Also `/sys/class/hwmon/{hwmon}/temp{n}_input` /1000, name = hwmon `name` plus lowercase `temp{n}_label` if present | Unreadable/invalid temperatures are excluded from this array and named separately in `unreadable_sensors`. hwmon names starting `acpitz` skipped to avoid duplicate zones. Empty array → “sensors n/a”. Sorted hottest first, name breaks ties. Hottest means hottest readable sensor, not full sensor coverage. Not fixed hwmon indices. |
| ` · n unreadable` / ` · n n/a`; overlay `unreadable …` | `thermal.unreadable_sensors[]` | Sorted, deduplicated names of discovered sensors with readable names but failed/invalid temperature reads; same naming rules as readable sensors | Empty if none found; not a count of undiscovered hardware. The count is appended to the fan line, never the hottest line: ` · n unreadable` if it fits the inner width, otherwise ` · n n/a` if that fits, otherwise omitted. The suffix uses inactive styling. The overlay lists one `unreadable {name}` row per sensor after readable sensors. |
| `fan … rpm`, overlay `fan1`, `fan2`, … | `thermal.fans_rpm[]` | `/sys/class/hwmon/{hwmon}/fan{n}_input`, unsigned RPM (except skipped acpitz hwmons) | Unreadable/invalid fans omitted; empty list shown as n/a. Displayed with a trailing `?` (e.g. `fan 2? rpm`) when 1–99 RPM: no spinning fan turns that slowly and a stopped one reads 0. JSON keeps the raw value. Overlay numbering is collection order, not hardware connector identity. |
| Labelled power `… W` (GPU panel and overlay) | `thermal.power_rails[].name`, `.watts` | `/sys/class/hwmon/{hwmon}/power{n}_input`, fallback `power{n}_average`, microwatts /1,000,000; label `power{n}_label`, fallback `{hwmon name} power{n}` | Missing/invalid values omitted. All `acpi_fan` power channels are excluded: their ACPI fan-state rating is not a system power reading. The optional `spbm` (spark_hwmon) driver contributes only `sys_total`, `soc_pkg`, `dc_input`, named by those labels, and drops readings ≥4294967295000 µW (invalid sentinel). Other hwmon power channels are unchanged. No accepted rails → empty array and no GPU-panel rail line; scope follows label, not necessarily whole system. Input/average semantics belong to driver. |
| `critical …°C` | `thermal.critical_c` | Minimum `/sys/class/thermal/{thermal_zone*}/trip_point_{n}_temp` /1000 among entries whose corresponding `_type` is `critical` | None → `"not supported"`; not a hardcoded 104.8 °C. |
| Thermal border / alert level | `thermal.level` | Compare hottest sensor to global minimum critical trip as in alert table | `ok` with no sensor or no critical point. Not proof temperatures are safe. |

On the Gigabyte AI TOP ATOM (driver 595, kernel 6.17) the ACPI fan (`acpi_fan`,
`fine_grain_control=0`) reports a constant 2 RPM (target 3) at idle and at 88 °C
under full GPU load (load test 2026-12-08), so the value is firmware telemetry that
doesn't track the fan; physical fan speed was not measured.

The thermal rule compares all collected sensor types against one lowest zone
critical point; it does not match each sensor to its own rated limit. The `t`
overlay also repeats disk temperature and SMART fields documented above.

## Engines

Engine discovery uses **HTTP GETs only**, to loopback or an address this machine
itself listens on. Default and configured ports are supplemented by listening
sockets linked from GPU processes' `/proc/{pid}/fd` (or another process in the
same container, or a non-container process that is the direct parent of a
non-container GPU process in the same session, `/proc/{pid}/stat` fields 4 and
6, parent PID > 1) to `/proc/net/tcp{,6}` (`0A` state). A wildcard or loopback
socket owner probes `127.0.0.1`; a socket on one specific local IP probes that
IP (the largest GPU owner among specific sockets, with its own address), and a
loopback socket or any Docker owner on the same port wins. TCP `PublicPort` mappings in
Docker `GET /containers/json` over
`/var/run/docker.sock`. Docker bindings with IP `""`, `0.0.0.0`, `::`,
`127.0.0.1`, or `::ffff:127.0.0.1` use `127.0.0.1`. A Docker port published
on another specific IP supplies an owner at that IP only if the same IP:port is
a LISTEN socket on this host and the owner came from that binding's container.
A wildcard/loopback socket owner or loopback Docker mapping takes precedence.
Specific-IP Docker discovery needs Docker's userland-proxy listener; it cannot
find such a publish with `userland-proxy=false`.

For each port, choose the probe IP in this order:

1. The owner's IP (Docker binding or socket owner).
2. The sticky IP retained for a previously identified engine, as described below.
3. For a default or configured port only, if no listener on that port is
   `loopback_reachable` (wildcard, `127.0.0.1`, or `::ffff:127.0.0.1`), use
   the first other local, specific LISTEN address on that port: all IPv4 before
   IPv6, then ascending address order. This also discovers native engines
   listening only on a specific local IP.
4. `127.0.0.1`.

Only a current owner makes a port GPU-owned; a sticky entry or a specific-IP
listener without a GPU-process owner does not qualify for generic `openai`
identification.
Traffic **never leaves this machine**. Fixtures and recordings key HTTP bodies
by port, not IP, and never store probe IPs.

Default ports, in configuration order: **8000, 11434, 8080, 30000, 8188, 1234,
8355, 8123, 9931, 13305**. These cover common vLLM/TRT-LLM/NIM/Dynamo, Ollama,
llama.cpp, SGLang, ComfyUI, LM Studio/mistral.rs, Spark TRT-LLM deployments,
current llama.cpp, and Lemonade ports; a port number alone never identifies an
engine. `engine_ports` adds ports rather than replacing these defaults.

A port outside the default and configured lists becomes **sticky** only when
an engine is positively identified there through a current owner. Save or
refresh its probe IP and the owner's container ID, or `(pid, start_ticks)` when
there is no container. Sticky ports remain in the probe set after a model
unloads or its GPU process disappears, while the same container or process
lives. Each sample drops a container entry if no process has a matching
container ID (either ID may be a prefix of the other), or a process entry if no
process has both the same PID and start ticks. A `ConnectionRefused` probe also
drops the entry. A sticky row without a current owner uses the existing
engine-tag fallback for PID/container association, not the saved identity.
A sticky port remembered at a specific (non-loopback) IP is probed only while
that IP:port still has a LISTEN socket on this machine. Otherwise probing is
skipped and resumes when the listener returns.

### Identification and passive-only limits

Known Prometheus kinds use their appropriate endpoint on later probes:
`trtllm` → `/prometheus/metrics`, `nim` → `/v1/metrics`, and the other Prometheus
kinds → `/metrics`. An unsuccessful or no-longer-matching scrape falls through
to full identification unless the error is terminal. `basalt` is not a
Prometheus kind and always uses full identification. Full identification tries:

1. `/v1/models`: pick the first `data[]` entry whose `id` is a nonempty string
   other than `"default"` and whose `status` is absent or equals `"loaded"`
   (either `"loaded"` or `{"value": "loaded"}`).
   If none qualifies, pick the first entry with a nonempty string `id`.
   Read `owned_by` from the picked card, falling back to `data[0].owned_by`.
   This selection applies everywhere a single model ID is read from
   `/v1/models`, including refreshes.
   HTTP 401/404 and malformed bodies do not themselves identify an engine.
   Connection refusal or interruption aborts this step's probe; a timeout or
   WouldBlock does not: continue identification without an ID/ownership marker.
   A `/v1/models` timeout alone never hides an otherwise detected engine or
   triggers port backoff.
2. If `owned_by` is `tensorrt_llm`, scrape `/prometheus/metrics` for TRT-LLM.
   Keep a `trtllm` row with the model even without metrics. **Never GET
   `/metrics` on this identified TRT-LLM port:** trtllm-serve's endpoint is a
   JSON iteration-stats queue that drains on read, not a passive Prometheus
   scrape. Missing Prometheus metrics yield `"enable return_perf_metrics"`.
   If the cached kind is `trtllm` but `/v1/models` supplies no ownership marker,
   retain that kind only when `/prometheus/metrics` still matches. Otherwise
   skip both `/v1/metrics` and `/metrics` and continue with the non-metrics
   checks below: a replacement service can be found, or the old row expires
   under the three-miss rule.
   If `owned_by` is `basalt`, or `/v1/models` timed out on a cached `basalt`
   row whose port is not marked TRT-LLM, GET `/metrics` and parse it as
   Basalt's JSON status document (see Basalt below). The model is that
   document's `engine.model`, else the `/v1/models` ID, else the last model.
   A non-JSON or failed non-terminal response keeps a `basalt` row with the
   model and `"not supported"` fields.
3. `/v1/metrics`: any metric in the `nim` table below identifies NIM, including
   older unprefixed metrics and newer backend-prefixed metrics.
4. `/metrics`: match parsed metric-name prefixes, not comments or arbitrary
   substrings, in precedence order `dynamo_frontend_` → `dynamo`, `lemonade_` →
   `lemonade`, `mistralrs_` → `mistralrs`, `trtllm_` or `trtllm:` → `trtllm`,
   `sglang:` → `sglang`, `llamacpp:` → `llamacpp`, `vllm:` → `vllm`.
5. Without recognized metrics, llama.cpp or SGLang's `/v1/models` ownership
   marker still gives a kind and model row. Metrics show `"start with --metrics"`
   for `llamacpp` and `"start with --enable-metrics"` for `sglang`.
6. LM Studio's native `/api/v1/models` `models[]` with a `loaded_instances`
   array identifies `lmstudio`. Read loaded model IDs from
   `models[].loaded_instances[].id`. If v1 fails non-terminally or returns 200
   without that schema, use `/api/v0/models` `data[]` entries with
   `state == "loaded"` and their `id`. Join loaded IDs with `", "` for
   `E.model`; no loaded IDs means `null`. An OpenAI ownership marker does not
   identify LM Studio.
7. Ollama `/api/ps`, identified by a `models` array.
8. ComfyUI `/system_stats`, identified by a `system` property; `/queue` supplies
   running and waiting workflow counts.
9. Otherwise, a port associated with a GPU process that returned a nonempty
   `/v1/models` ID gets an `openai` row with that model. A port present only in
   the default/configured list cannot receive this generic fallback.

Outside the `/v1/models` exceptions above and the served-model refresh below,
connection refusal, timeout/WouldBlock, or interruption aborts identification
for that port; other endpoint errors advance to the next applicable step.
No inference, generation health check, POST, or model-load endpoint is used.
**Ollama and LM Studio have no supported passive request/KV/token metrics**:
Ollama shows resident models and sizes, LM Studio shows loaded model IDs only.
Loaded models do not imply running inference. Open WebUI's bundled-Ollama
container can publish only its UI port (8080/12000), not Ollama's 11434;
gracetop cannot discover the internal Ollama unless its API is published.
Triton is not supported.

Defaults: probes every 5000 ms, per HTTP request timeout 200 ms, total HTTP
probe-loop budget 400 ms. A timed-out port backs off for 60 seconds (except
`/v1/models` timeouts); refused ports are retried next period.
Docker discovery is separate from that HTTP loop
and can have its own one-second socket deadline. Engines are cached between
probes; exhausting the loop budget can retain old, unprobed results for fewer
than three probe periods. Three consecutive unprobed periods expire a cached
engine; probe order rotates to avoid starving later ports. A failed probe
generally removes its row rather than returning an unavailable engine.
An absent row does not prove no engine runs.

In the table `E` means `engines[]`. Running/waiting gauges are **summed** across
labelled engine series; KV uses the **maximum**, except for mistral.rs's derived
block ratio below. Token rates sum deltas of matching labelled counter series.
Alternate names are tried in the listed order, first present name wins.
Invalid/nonfinite samples are skipped. Counts are gauge sums cast to `u32`;
KV fractions are multiplied by 100 without clamping. Model-label selection is
the first parsed `model_name`, not a per-model breakdown.

| Shown name | JSON path | Source / formula / units | Unavailability / limits |
| --- | --- | --- | --- |
| Engine kind | `E.kind` | Endpoint identification above: `vllm`, `sglang`, `llamacpp`, `trtllm`, `ollama`, `comfyui`, `lmstudio`, `nim`, `dynamo`, `mistralrs`, `lemonade`, `basalt`, `openai` | Failed discovery → no row. Heuristic, not executable verification. |
| `kind:port` | `E.port` | Probed TCP port number | Always present per row; not a process ID. |
| Model | `E.model` | Selected `/v1/models` ID as above, normalized as below; Prometheus `model_name` label is the fallback when the model API is refused/unavailable. LM Studio uses its loaded IDs, normalized individually before joining | `null` when neither source supplies a model, and for Ollama/ComfyUI. Multiple labelled models are not separate rows. |
| `run` / `wait` | `E.running`, `E.waiting` | Sum of each selected running/waiting gauge across label sets; ComfyUI `/queue` lengths `queue_running`, `queue_pending`; Basalt `live.slots.active`, `live.queued` | Missing gauge/invalid queue → `"not supported"`; Ollama, LM Studio and generic `openai` unsupported. See enablement reasons below. |
| `KV …%` | `E.kv_cache_pct` | Selected fraction gauge maximum ×100; mistral.rs uses summed used blocks / summed total blocks ×100 when total >0 | Missing/invalid → `"not supported"`; Ollama/LM Studio/ComfyUI/generic `openai` unsupported. Not total GPU memory usage. |
| `… tok/s` (generation); prompt throughput (JSON-only) | `E.prompt_tokens_per_s`, `E.gen_tokens_per_s` | Sum of per-series counter deltas below ×1000 / elapsed milliseconds between probes | Missing counter → `"not supported"`; first probe, changed series/kind/model, any series reset, or nonpositive elapsed → `"warming up"`. These average between probes, not sampler ticks or per-request latency. |
| `loaded: name size` / `idle` | `E.loaded_models[].name`, `.size_bytes` | Ollama `/api/ps` `models[].name`, `models[].size`, bytes | Missing name/size omits item. Empty models is a detected idle Ollama, not an absent endpoint; `size_vram` is not used. Other kinds return empty list. |
| Owner PID (JSON-only) | `E.pid` | Listening-socket association to a GPU process (directly, through a process in the same container, or through its same-session non-container parent); otherwise Docker-public-port matching GPU process with largest known GPU bytes; otherwise any process tagged with the same engine kind, preferring known/larger GPU allocation, then lower PID | `null` without an association; a CPU-only tagged process can be selected by the final fallback, which is not proof of socket ownership. |
| `[container]` | `E.container` | Associated process container name, fallback 12-character ID | `null` without associated container; Docker naming requires socket access. |

Without metrics, all five running/waiting/KV/prompt-rate/generation-rate fields
use the exact reason `"start with --metrics"` for `llamacpp`,
`"start with --enable-metrics"` for `sglang`, or
`"enable return_perf_metrics"` for `trtllm`. Other unsupported/missing metric
fields use `"not supported"`; unknown is never replaced with zero.

For any non-Ollama row, when **all five** fields `running`, `waiting`,
`kv_cache_pct`, `prompt_tokens_per_s`, and `gen_tokens_per_s` are
`Val::Unavailable(r)` with the **same** reason, and that reason is neither
`"not supported"` nor `"warming up"`, the TUI renders exactly
`  metrics off: <reason>` after the model, then the container ` [name]` if
present, instead of the KV meter, run/wait counts, graph and tok/s rate.
Mixed reasons or either excluded reason keep the normal row. Text is clipped
to the row width; JSON unavailable fields and schema are unchanged.

Model IDs from every `/v1/models` read and LM Studio's loaded IDs use
`display_model_id`: for IDs starting with `/`, `./`, `../`, or `~/`, a last
component ending in `.gguf` (ASCII case-insensitive) shows as that file name
without `.gguf`, keeping the quantization in view; other path-like IDs pass through
`shorten_model`.
`shorten_model` turns an HF cache path segment `models--org--name` into
`org/name` (preserving later `--`); otherwise it takes the last nonempty path
component, with sanitization. Other IDs are sanitized but otherwise unchanged:
`Qwen/Qwen3-0.6B` stays intact. These normalized values appear in both JSON
and the TUI. Prometheus fallback labels retain their existing shortening rules.

The served ID or shortened fallback is cached per port and metrics label while
the engine remains cached. Initial identification seeds that cache from the
already-read `/v1/models` response rather than fetching it twice. A changed
metrics label triggers another `/v1/models` lookup; an unchanged nonempty label
on a known metrics kind does not. Exporters without a `model_name` label
(such as mistral.rs, Dynamo and Lemonade) refresh `/v1/models` on every probe
of the port; failed refreshes retain the previous model. For labelled exporters,
failed/malformed/empty refresh responses keep the label fallback; timed-out or
budget-interrupted refreshes retry next probe. A served-model refresh failure
does not put an otherwise detected engine into the port's timeout backoff.

Except for the `metrics off: <reason>` row above, generic engine rows allocate
space in this priority order: `kind:port`, `run`/`wait`, KV, `[container]`,
model, then generation `tok/s` graph and rate.
Container names longer than 12 characters are shortened to at most 12 including
`…`; the brackets are additional. Long models end in `…`; the model is omitted
when fewer than eight columns remain after higher-priority reservations.
Ollama's loaded-model rows and ComfyUI's layout are unchanged.

### Exact Prometheus metric names

Each comma-separated list gives fallback names in order. `—` means no supported
metric and yields `"not supported"`, not zero.

| Kind / scrape path | Running / waiting gauges | KV fraction gauge (fallbacks in order) | Prompt / generation counters |
| --- | --- | --- | --- |
| `vllm` · `/metrics` | `vllm:num_requests_running` / `vllm:num_requests_waiting` | `vllm:kv_cache_usage_perc`, `vllm:gpu_cache_usage_perc` | `vllm:prompt_tokens_total` / `vllm:generation_tokens_total` |
| `sglang` · `/metrics` | `sglang:num_running_reqs` / `sglang:num_queue_reqs` | `sglang:token_usage` | `sglang:prompt_tokens_total` / `sglang:generation_tokens_total` |
| `llamacpp` · `/metrics` | `llamacpp:requests_processing` / `llamacpp:requests_deferred` | `llamacpp:kv_cache_usage_ratio` | `llamacpp:prompt_tokens_total` / `llamacpp:tokens_predicted_total` |
| `trtllm` · `/prometheus/metrics` | `trtllm:num_requests_running`, `trtllm_num_requests_running`, `vllm:num_requests_running` / `trtllm:num_requests_waiting`, `trtllm_num_requests_waiting`, `vllm:num_requests_waiting` | `trtllm_kv_cache_utilization`, `trtllm:kv_cache_usage_perc`, `trtllm_kv_cache_usage_perc`, `vllm:kv_cache_usage_perc`, `vllm:gpu_cache_usage_perc` | `trtllm:prompt_tokens_total`, `trtllm_prompt_tokens_total`, `vllm:prompt_tokens_total` / `trtllm:generation_tokens_total`, `trtllm_generation_tokens_total`, `vllm:generation_tokens_total` |
| `nim` · `/v1/metrics` | `num_requests_running`, `vllm:num_requests_running`, `sglang:num_running_reqs` / `num_requests_waiting`, `vllm:num_requests_waiting`, `sglang:num_queue_reqs` | `gpu_cache_usage_perc`, `kv_cache_usage_perc`, `vllm:kv_cache_usage_perc`, `vllm:gpu_cache_usage_perc`, `sglang:token_usage` | `prompt_tokens_total`, `vllm:prompt_tokens_total`, `sglang:prompt_tokens_total` / `generation_tokens_total`, `vllm:generation_tokens_total`, `sglang:generation_tokens_total` |
| `dynamo` · `/metrics` | `dynamo_frontend_active_requests`, `dynamo_frontend_inflight_requests` / `dynamo_frontend_queued_requests` | — | `dynamo_frontend_input_tokens_total` / `dynamo_frontend_output_tokens_total` |
| `mistralrs` · `/metrics` | `mistralrs_sequences_running` / `mistralrs_sequences_waiting` | sum(`mistralrs_kv_cache_blocks_used`) / sum(`mistralrs_kv_cache_blocks_total`), only when total >0 | `mistralrs_prefill_tokens_processed_total` / `mistralrs_decode_tokens_processed_total` |
| `lemonade` · `/metrics` | — / — | — | `lemonade_prompt_tokens_total` / `lemonade_output_tokens_total` |

**Basalt** (`basalt` · `/metrics`, JSON, not Prometheus): running is
`live.slots.active`, waiting is `live.queued` (nonnegative integers that fit
`u32`, else `"not supported"`). Prompt and generation rates use the counters
`totals.prompt` (prompt tokens, including reused cache) and `totals.written`
(generated tokens) with the same delta rules as above; a changed `totals.since`
(Basalt's accounting window) counts as a reset and warms up. Totals advance when
requests finish, so a long request shows as a burst. There is no KV fraction;
`kv_cache_pct` is `"not supported"`.

Despite its name, vLLM **`kv_cache_usage_perc` is a 0–1 fraction**: 0.81 becomes
81%. This conversion is intentionally different from PSI, where 0.81 stays
0.81%. Engine compatibility is limited to the metric names above; recognizing
a kind does not guarantee that version exposes every field. Dynamo counts
frontend requests (its queue includes routing/prefill), while mistral.rs counts
sequences; neither is necessarily a count of currently GPU-executing requests.

## Processes

The collector enumerates numeric `/proc` entries plus all NVML-reported PIDs.
A non-GPU PID without readable/parseable stat and status is omitted. An NVML PID
is retained as `(not visible)`, with user `?`, host RSS/anon zero and CPU
unavailable when those files are inaccessible. GPU visibility and `/proc`
visibility are distinct. JSON stays footprint-descending with PID ascending as
tie-break; TUI sorting/filtering changes the view, not the snapshot.

In this table `P` means `processes[]`.

| Shown name | JSON path | Exact source / formula / units | Unavailability / limits |
| --- | --- | --- | --- |
| `PID` | `P.pid` | `/proc` directory name or NVML process PID | Always present for a row. |
| Start identity (JSON-only) | `P.start_ticks` | `/proc/{pid}/stat` field 22, clock ticks since boot; together with PID keys rates and peaks | `0` if stat unreadable/invalid for a retained GPU PID. Not wall-clock Unix time. |
| `USER` | `P.user` | `/proc/{pid}/status` first Uid (real UID); name lookup in `/etc/passwd` cached for 60 seconds | Unknown UID → numeric string; missing/hidden → `?`. |
| `NAME` | `P.name` | `/proc/{pid}/stat` comm between first `(` and last `)` | `(not visible)` for retained inaccessible GPU process. Not full executable path. |
| `CMD` | `P.cmd` | `/proc/{pid}/cmdline`, NUL-separated arguments joined by spaces and trimmed | Empty string if unreadable. Can contain private arguments in live JSON; recording redaction is a separate operation. |
| `CPU%` | `P.cpu_pct` | JSON: delta stat fields 14+15 / `sysconf(_SC_CLK_TCK)` /dt ×100, keyed by (PID,start_ticks). TUI: this value divided by online core count by default (minimum divisor 1); `proc_per_core = true` or `--proc-per-core` leaves it per-core | No valid delta or zero clock ticks → `"warming up"` if row visible; otherwise `"not visible"` when no rate can be calculated. JSON is always per-core and can exceed 100% across threads/cores. TUI mini graphs use the same selected scale as its CPU% column. |
| `RSS` | `P.rss_bytes` | `/proc/{pid}/status` `VmRSS` ×1024, saturating multiply | Missing VmRSS or inaccessible retained row → `0`, not an unavailable object. Includes shared resident host pages. |
| Anon RSS (hint input, JSON-only) | `P.anon_bytes` | `/proc/{pid}/status` `RssAnon` ×1024, saturating multiply | Missing/inaccessible → `0`. Not NVML allocation size or total model size. |
| `GPU` | `P.gpu_bytes` | NVML per-process allocation map: maximum within a device, sum across devices | No reported GPU association → `null` (blank cell); any encountered unknown size → `{"unavailable":"size unavailable"}`. Failed queries can hide associations entirely. |
| `FOOTPRINT` | `P.footprint_bytes` | Saturating `rss_bytes + known gpu_bytes` | Unknown/unreported GPU bytes add nothing; may understate the row. Sorting aid, not exclusive physical ownership. |
| `SESS PEAK` after `RSS` | `P.peak_rss_bytes` | Maximum sampled RSS for the same (PID,start_ticks) in this collector session | Plain number; zero fallbacks can occur as above. Shown when width permits, not JSON-only. Not kernel lifetime VmHWM. |
| `SESS PEAK` after `GPU` | `P.peak_gpu_bytes` | Maximum known sampled GPU size for same identity; retains previous known peak through unknown sizes | `null` until known. Shown when width permits. In-memory only, not lifetime maximum. |
| Container ID/name in `NAME` | `P.container.id`, `P.container.name` | `/proc/{pid}/cgroup` 64-hex ID after docker-, /docker/, cri-containerd-, or /libpod-; ID displayed as first 12 chars. Name = Docker socket `/containers/json` matching `Id`, first `Names` entry without leading slash | Whole container `null` if no ID; name `null` on missing/malformed/inaccessible Docker response; ID remains. |
| Engine suffix | `P.engine` | Case-insensitive comm name / basenames (text after the last `/`) of the first three NUL-separated cmdline elements for NVML-associated processes, or container name for any process. Tags: lmstudio (lmstudio/llmster/lm-studio), mistralrs (mistralrs/mistral.rs), lemonade, dynamo, vllm, ollama, llamacpp (llama-server/llama.cpp/llama_cpp), sglang, trtllm (trtllm/tensorrt_llm/tensorrt-llm), comfyui, basalt | `null` without match. Executable/module-name heuristic, not evidence the endpoint is serving; parent-directory names do not classify a process. |
| `HINT` | `P.hints[]` | `loading copy?` when the double-copy rule matches, including recent RssAnon growth | Empty if rule does not match/measurements unknown, and once RssAnon has not grown for 60 s, so engines that keep weights or experts in host memory by design stop warning. Not proof the copy is unnecessary. |

The TUI's NAME base uses the first space-delimited token of `P.cmd` (argv0)
instead of `P.name` only when the latter is exactly 15 characters and argv0
starts with it, recovering kernel-truncated comm names. Engine/container
suffixes are appended to that base before clipping. NAME and USER overflow
with a trailing `…` filling their column, rather than silent clipping. Only
when the NAME base itself is clipped (including space reserved for the overflow
`…`) and ends in a digit does NAME preserve its last three characters after the
ellipsis instead (for example `VLLM::W…TP0`). JSON name/user values are unchanged.

**Container names require existing access to `/var/run/docker.sock`.** gracetop
does not request permissions or elevate. Names refresh no more often than every
5 seconds; failed/invalid Docker responses clear names and delay retry for
60 seconds. Container IDs can still be shown without socket access.

RSS plus GPU footprint is useful on GB10 because the observed CUDA allocation
is outside RSS/cgroup accounting. It is not universally additive on all memory
architectures; shared pages, driver accounting, UMA allocation modes and
non-atomic reads can overlap. Do not sum process footprints as a physical-pool
ledger. Peaks disappear when an identity is no longer in the sampled set; a
reused PID does not inherit another process's peak when start_ticks is readable.

## Session histories (not serialized)

`History` is in-memory only, capped at `cap = 1000` samples per series, newest at
the back; per-process CPU histories keep 10 samples. Keyed histories are pruned
when their core id, process identity (PID plus start ticks) or engine identity
(port plus kind) leaves the snapshot. No JSON paths exist for these fields.

| History field | Source / formula | Missing behavior and meaning |
| --- | --- | --- |
| `mem_used_frac` | `(memory.total_bytes − memory.available_bytes) / memory.total_bytes` | Skip if total zero or available unknown. This is non-available headroom fraction, not sum of occupied ledger segments. |
| `mem_gpu_frac`, `mem_apps_frac`, `mem_cache_frac`, `mem_free_frac` | Corresponding ledger bytes / `memory.total_bytes` | Skip all when total is zero; skip GPU when GPU bytes are unknown. |
| `gpu_util` | Device whose index is 0, `util_pct /100` | Skip if unknown/missing. First GPU only. |
| `cpu_busy` | `cpu.total_pct /100` | Skip if unknown. |
| `core_busy[id]` | Per-core `busy_pct /100` | Skip unknown values; prune absent core ids. |
| `fabric_rx_bytes_per_s`, `fabric_tx_bytes_per_s` | Per-direction sum over up CX7 links, choosing RDMA when available, otherwise netdev | Omit unavailable contributions; no readable rate → skip sample, not zero. Does not add RDMA and netdev for the same direction. |
| `net_bytes_per_s` | Sum known RX+TX over `net.other[]` | Same partial/skip behavior; tunnel double counting is possible. |
| `disk_bytes_per_s` | Sum known reads+writes over selected block devices | Same partial/skip behavior. |
| `proc_cpu[(pid, start_ticks)]` | Process `cpu_pct /100`, not clamped (may exceed 1) | Skip unknown values; retain at most 10 samples, prune absent identities. |
| `engine_gen_tps[(port, kind)]` | Engine `gen_tokens_per_s` | Skip unknown values; prune absent identities. |

History graphs use btop-style braille (two samples per cell), block or tty symbols.
Fraction graphs clamp values to 0–1 for rendering; rate graphs scale to the visible
window's maximum. Process CPU mini graphs divide by online core count unless
per-core display is enabled, then clamp to 1 and lift fractions in 0.001–0.05 to
0.05 so low activity remains visible. Unknown samples are skipped
rather than shown as zero, so adjacent points need not be equally spaced in time.
Histories and process peaks are not persisted.

## Snapshot field inventory

The following lists every field of `Snapshot` and its nested model types. Paths,
sources, transformations, missing states and limits are described above;
non-numeric metadata is included so the JSON contract can be checked as well.

- `Snapshot`: `schema_version`, `taken_unix_ms`, `interval_ms`, `header`, `memory`, `gpu`, `cpu`, `net`, `thermal`, `disk`, `processes`, `engines`, `alerts`.
- `Header`: `hostname`, `model`, `platform`, `driver_version`, `cuda_version`, `kernel`, `uptime_secs`, `self_cpu_pct`, `self_rss_bytes`, `is_root`.
- `Alert`: `level`, `source`, `message`.
- `Memory`: `total_bytes`, `ledger`, `available_bytes`, `large_free_bytes`, `large_block_bytes`, `lowest_available`, `swap_total_bytes`, `swap_used_bytes`, `pressure`, `level`.
- `Ledger`: `gpu_bytes`, `gpu_coverage`, `apps_bytes`, `shm_bytes`, `kernel_bytes`, `cache_bytes`, `free_bytes`, `unaccounted_bytes`.
- `GpuCoverage`: `visible_procs`, `total_procs`, `complete`, `note`.
- `LowWater`: `bytes`, `at_unix_ms`.
- `MemPressure`: `some_avg10`, `full_avg10`, `swap_in_bytes_per_s`, `swap_out_bytes_per_s`, `major_faults_per_s`, `oom_kills_since_start`.
- `GpuPanel`: `devices`.
- `GpuDevice`: `index`, `name`, `unified`, `vram_total_bytes`, `vram_used_bytes`, `util_pct`, `sm_clock_mhz`, `sm_clock_max_mhz`, `pstate`, `temp_c`, `power_w`, `energy_j`, `throttle_reasons`, `alloc_bytes`.
- `Cpu`: `total_pct`, `cores`, `clusters`, `load_avg`, `pinned_cores`.
- `Core`: `id`, `kind`, `busy_pct`, `freq_mhz`.
- `CoreCluster`: `kind`, `perf`, `core_ids`, `busy_pct`, `avg_freq_mhz`, `freq_cores`, `max_freq_mhz`.
- `Net`: `links`, `other`, `peer`.
- `NetLink`: `iface`, `rdma_dev`, `up`, `speed_mbps`, `rx_bytes_per_s`, `tx_bytes_per_s`, `rdma_rx_bytes_per_s`, `rdma_tx_bytes_per_s`, `errors`.
- `NetIface`: `iface`, `kind`, `up`, `rx_bytes_per_s`, `tx_bytes_per_s`.
- `Peer`: `iface`, `ip`, `hostname`.
- `Disk`: `devices`, `filesystems`, `io_pressure_some_avg10`.
- `BlockDev`: `name`, `read_bytes_per_s`, `write_bytes_per_s`, `temp_c`, `smart`.
- `Smart`: `critical_warning`, `percentage_used`, `available_spare_pct`, `media_errors`.
- `Filesystem`: `mount`, `total_bytes`, `avail_bytes`, `used_bytes`.
- `Thermal`: `sensors`, `fans_rpm`, `power_rails`, `unreadable_sensors`, `critical_c`, `level`.
- `Sensor`: `name`, `temp_c`.
- `PowerRail`: `name`, `watts`.
- `Process`: `pid`, `start_ticks`, `user`, `name`, `cmd`, `cpu_pct`, `rss_bytes`, `anon_bytes`, `gpu_bytes`, `footprint_bytes`, `peak_rss_bytes`, `peak_gpu_bytes`, `container`, `engine`, `hints`.
- `Container`: `id`, `name`.
- `Engine`: `kind`, `port`, `model`, `running`, `waiting`, `kv_cache_pct`, `prompt_tokens_per_s`, `gen_tokens_per_s`, `loaded_models`, `pid`, `container`.
- `LoadedModel`: `name`, `size_bytes`.
- Non-snapshot `History`: `cap`, `mem_used_frac`, `mem_gpu_frac`, `mem_apps_frac`, `mem_cache_frac`, `mem_free_frac`, `gpu_util`, `cpu_busy`, `core_busy`, `fabric_rx_bytes_per_s`, `fabric_tx_bytes_per_s`, `net_bytes_per_s`, `disk_bytes_per_s`, `proc_cpu`, `engine_gen_tps`.
- Non-snapshot source/fixture `FsStat` (`statvfs.json`, keyed by mount): `total_bytes`, `avail_bytes`, optional `free_bytes`. Live `free_bytes` is `f_bfree × f_frsize` with saturating multiplication; older fixtures omit it and replay it as `None`. The snapshot carries the derived `used_bytes`, not this source `free_bytes`.

## Notes for maintainers

Observed differences from the approved design prose or model comments are
recorded here rather than presenting intended behavior as shipped:

- The design's blanket “every metric is a value or unavailable” rule is not
  universal in the model: missing MemTotal gives a zero ledger, several host
  fields default to zero, and failed discovery often produces an empty list.
  These cases are documented above; `ok` panel level does not establish health.
- `GpuCoverage` model comments call its counts process entries; the collector
  counts distinct PIDs across devices. Either compute or graphics query failure
  discards that device's process list and makes coverage incomplete.
- Unsupported NVML framebuffer reporting is treated as unified memory; other
  memory-query errors remain unavailable rather than implying UMA. This is not
  a positive UMA-capability check.
- The design's cache formula is ordinary signed arithmetic. The implementation
  uses saturating unsigned additions and subtraction; only unaccounted is signed
  and never clamped. Negative residual bars rescale positive terms, rather than
  drawing a negative segment.
- The stuck-clock wording says “no reason reported”; code permits non-slowdown
  reason bits. The actual predicate is no slowdown-mask bit, as documented.
- The design mentions SM/graphics clocks and an energy accumulator; only SM
  clocks are collected, and energy is exposed in JSON but not rendered.
- The design allows ARP or LLDP for peer discovery; code uses ARP and `/etc/hosts`
  only. `NetLink.errors` comments mention RDMA errors; code sums only netdev
  rx_errors and tx_errors.
- Other-network throughput history is plotted when no CX7 links are present.
  Memory-used and disk-rate histories remain collected but are not plotted;
  aggregate CPU history is plotted with at least two spare CPU-box rows.
  Memory-ledger, per-core, fabric and engine histories are also plotted.
- The thermal critical point is discovered, not hardcoded, and the same minimum
  is compared with every collected sensor, including hwmon temperatures.
- SMART media_errors reads only the low 64 bits of the NVMe counter; the model
  cannot represent the full 128-bit protocol counter.

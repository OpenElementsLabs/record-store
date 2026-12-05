//! Read-only discovery of storage this node could use.
//!
//! Discovery never enrolls, formats, mounts, or claims anything. It answers one
//! question — "what could I put a device on?" — so an administrator can write a
//! `[[storage.devices]]` entry without guessing at paths. Nothing here changes
//! cluster state, and a discovered path participates only once somebody declares
//! it.
//!
//! The filtering is a pure function over mount entries so it can be tested
//! without a machine that happens to have the right disks in it. Only the entry
//! source is platform specific.
//!
//! Reading the mount table and measuring a mount are blocking system calls, and
//! `statvfs` on an unreachable network share can hang indefinitely. None of it
//! runs on a runtime worker: every probe runs on the blocking pool, under a
//! shared concurrency limit and a per-probe deadline. A mount whose probe misses
//! its deadline is reported as unavailable rather than waited for.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use record_store_cluster::{
    DeviceCapacity, DeviceDiscovery, DeviceDiscoveryError, DeviceHealth, DeviceKind,
    DiscoveredDevice, HardwareMetadata,
};
use tokio::{sync::Semaphore, task::JoinSet, time::Instant};

/// One mounted filesystem, as the platform describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountEntry {
    /// Backing device, for example `/dev/sda1`. Descriptive only.
    pub source: String,
    /// Where the filesystem is mounted.
    pub mount_point: PathBuf,
    /// Filesystem type, for example `ext4`.
    pub filesystem: String,
    /// Mount options exactly as reported.
    pub options: Vec<String>,
}

/// Filesystems that never hold object payloads.
///
/// These are kernel and runtime filesystems: memory-backed, virtual, or owned by
/// the container runtime. Offering one as storage would be offering RAM, or a
/// path that disappears on restart.
const PSEUDO_FILESYSTEMS: &[&str] = &[
    "autofs",
    "binfmt_misc",
    "bpf",
    "cgroup",
    "cgroup2",
    "configfs",
    "debugfs",
    "devpts",
    "devtmpfs",
    "efivarfs",
    "fuse.gvfsd-fuse",
    "fusectl",
    "hugetlbfs",
    "mqueue",
    "nsfs",
    "overlay",
    "proc",
    "pstore",
    "ramfs",
    "securityfs",
    "selinuxfs",
    "squashfs",
    "sysfs",
    "tmpfs",
    "tracefs",
];

/// Mount points Record Store must never propose.
///
/// The root and boot filesystems are the operating system. An administrator can
/// still declare any path explicitly — this list governs what is *suggested*,
/// and suggesting the root filesystem as object storage is how a full disk takes
/// the machine down with it.
const PROTECTED_MOUNTS: &[&str] = &["/", "/boot", "/boot/efi", "/efi", "/usr", "/var", "/etc"];

/// Returns whether a mount could plausibly hold Record Store payloads.
fn is_candidate(entry: &MountEntry) -> bool {
    if PSEUDO_FILESYSTEMS.contains(&entry.filesystem.as_str()) {
        return false;
    }
    if PROTECTED_MOUNTS.contains(&entry.mount_point.to_string_lossy().as_ref()) {
        return false;
    }
    // A read-only mount cannot take writes, and proposing one would produce a
    // device that fails on its first placement.
    if entry.options.iter().any(|option| option == "ro") {
        return false;
    }
    // Anything under a protected mount that is not itself a separate filesystem
    // has already been excluded by the mount table; what remains under /usr or
    // /etc is a bind mount of system state.
    PROTECTED_MOUNTS
        .iter()
        .filter(|protected| **protected != "/")
        .all(|protected| !entry.mount_point.starts_with(protected))
}

/// Maps a rotational hint onto a device kind.
fn kind_for(rotational: Option<bool>) -> DeviceKind {
    match rotational {
        // A filesystem is what Record Store actually writes to. The rotational
        // hint refines it only when the platform supplied one; guessing NVMe
        // from a device name would be inventing hardware facts.
        Some(true) => DeviceKind::Hdd,
        Some(false) => DeviceKind::Ssd,
        None => DeviceKind::FilesystemDirectory,
    }
}

/// Filters mount entries down to the mounts worth proposing.
///
/// `excluded` are paths already in use — the node's data directory and its
/// declared devices — so discovery never suggests something already registered.
/// The result is sorted by mount point and holds each mount point once.
#[must_use]
pub fn select(mounts: &[MountEntry], excluded: &[PathBuf]) -> Vec<MountEntry> {
    let excluded: BTreeSet<&Path> = excluded.iter().map(PathBuf::as_path).collect();
    let mut seen = BTreeSet::new();
    let mut selected: Vec<MountEntry> = mounts
        .iter()
        .filter(|entry| is_candidate(entry))
        .filter(|entry| !excluded.contains(entry.mount_point.as_path()))
        .filter(|entry| seen.insert(entry.mount_point.clone()))
        .cloned()
        .collect();
    selected.sort_by(|left, right| left.mount_point.cmp(&right.mount_point));
    selected
}

/// What probing one mount reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Measurement {
    /// Total bytes of the filesystem.
    pub total_bytes: u64,
    /// Bytes currently available to Record Store.
    pub available_bytes: u64,
    /// Whether the backing device is rotational, when the platform says so.
    pub rotational: Option<bool>,
}

/// Describes one selected mount.
///
/// `measurement` is `None` when the mount could not be probed in time; the
/// device is then reported as unavailable with no capacity, rather than with
/// numbers nobody read.
#[must_use]
pub fn describe(entry: &MountEntry, measurement: Option<Measurement>) -> DiscoveredDevice {
    let (total, available, rotational, health) = match measurement {
        // Nothing has inspected this hardware's health, and reporting
        // `Healthy` would be a reading nobody took.
        Some(measured) => (
            measured.total_bytes,
            measured.available_bytes,
            measured.rotational,
            DeviceHealth::Unknown,
        ),
        None => (0, 0, None, DeviceHealth::Unavailable),
    };
    DiscoveredDevice {
        current_path: entry.mount_point.clone(),
        // The backing device name is recorded as a hint, never as identity:
        // it can change across reboots.
        stable_hardware_identifier: None,
        kind: kind_for(rotational),
        capacity: DeviceCapacity {
            raw_bytes: total,
            usable_bytes: total,
            allocated_bytes: 0,
            reserved_bytes: 0,
            available_bytes: available,
        },
        health,
        hardware: HardwareMetadata {
            filesystem: Some(entry.filesystem.clone()),
            mount_point: Some(entry.mount_point.clone()),
            rotational,
            ..HardwareMetadata::default()
        },
    }
}

/// Filters mount entries down to devices worth proposing, measuring each one.
///
/// A synchronous composition of [`select`] and [`describe`]; `measure` and
/// `rotational` are called inline, so this must not be used on a runtime
/// worker with probes that can block.
#[must_use]
pub fn candidates(
    mounts: &[MountEntry],
    excluded: &[PathBuf],
    measure: &dyn Fn(&Path) -> (u64, u64),
    rotational: &dyn Fn(&str) -> Option<bool>,
) -> Vec<DiscoveredDevice> {
    select(mounts, excluded)
        .iter()
        .map(|entry| {
            let (total_bytes, available_bytes) = measure(&entry.mount_point);
            describe(
                entry,
                Some(Measurement {
                    total_bytes,
                    available_bytes,
                    rotational: rotational(&entry.source),
                }),
            )
        })
        .collect()
}

/// The blocking platform calls discovery depends on.
///
/// Both methods may block for as long as the kernel does; callers run them on
/// the blocking pool, never on a runtime worker.
pub trait MountProbe: Send + Sync + 'static {
    /// Reads the mount table.
    fn read_mounts(&self) -> Result<Vec<MountEntry>, DeviceDiscoveryError>;

    /// Measures one mount. A failed measurement reports zero bytes.
    fn measure(&self, entry: &MountEntry) -> Measurement;
}

/// The probe backed by the running system.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemProbe;

impl MountProbe for SystemProbe {
    fn read_mounts(&self) -> Result<Vec<MountEntry>, DeviceDiscoveryError> {
        read_mounts()
    }

    fn measure(&self, entry: &MountEntry) -> Measurement {
        Measurement {
            total_bytes: fs2::total_space(&entry.mount_point).unwrap_or_default(),
            available_bytes: fs2::available_space(&entry.mount_point).unwrap_or_default(),
            rotational: rotational_hint(&entry.source),
        }
    }
}

/// How many discovery probes may occupy blocking threads at once, across all
/// discovery requests.
pub const DEFAULT_PROBE_LIMIT: usize = 4;

/// How long one probe, including waiting for a free slot, may take.
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Why a probe produced no answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeFailure {
    /// Every slot stayed occupied until the deadline.
    Saturated,
    /// The probe was started but did not finish by the deadline.
    TimedOut,
    /// The probe panicked.
    Panicked,
}

/// Runs one blocking probe on the blocking pool, bounded by `permits` and by
/// `timeout`.
///
/// The permit moves into the blocking closure and is released only when the
/// blocking call actually returns. A probe abandoned at its deadline keeps its
/// thread — Rust cannot cancel a blocked system call — so it keeps its permit
/// too; that is what bounds the threads hung mounts can pin.
async fn run_probe<T, F>(
    permits: Arc<Semaphore>,
    timeout: Duration,
    work: F,
) -> Result<T, ProbeFailure>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let deadline = Instant::now() + timeout;
    let permit = tokio::time::timeout_at(deadline, permits.acquire_owned())
        .await
        .map_err(|_| ProbeFailure::Saturated)?
        // The semaphore is never closed.
        .map_err(|_| ProbeFailure::Saturated)?;
    let handle = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    });
    match tokio::time::timeout_at(deadline, handle).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(_)) => Err(ProbeFailure::Panicked),
        Err(_) => Err(ProbeFailure::TimedOut),
    }
}

/// Discovers mounted filesystems this node could store payloads on.
pub struct MountDiscovery {
    excluded: Vec<PathBuf>,
    probe: Arc<dyn MountProbe>,
    permits: Arc<Semaphore>,
    probe_timeout: Duration,
}

impl MountDiscovery {
    /// Creates a discovery of the running system that never proposes the
    /// supplied paths.
    #[must_use]
    pub fn new(excluded: Vec<PathBuf>) -> Self {
        Self::with_probe(
            excluded,
            Arc::new(SystemProbe),
            DEFAULT_PROBE_LIMIT,
            DEFAULT_PROBE_TIMEOUT,
        )
    }

    /// Creates a discovery over an explicit probe.
    ///
    /// At most `probe_limit` probes occupy blocking threads at once, and each
    /// probe gets `probe_timeout` from the moment it asks for a slot.
    ///
    /// # Panics
    ///
    /// Panics if `probe_limit` is zero, which would make discovery always fail.
    #[must_use]
    pub fn with_probe(
        excluded: Vec<PathBuf>,
        probe: Arc<dyn MountProbe>,
        probe_limit: usize,
        probe_timeout: Duration,
    ) -> Self {
        assert!(probe_limit > 0, "discovery needs at least one probe slot");
        Self {
            excluded,
            probe,
            permits: Arc::new(Semaphore::new(probe_limit)),
            probe_timeout,
        }
    }
}

#[async_trait]
impl DeviceDiscovery for MountDiscovery {
    async fn discover(&self) -> Result<Vec<DiscoveredDevice>, DeviceDiscoveryError> {
        let probe = Arc::clone(&self.probe);
        let mounts = run_probe(Arc::clone(&self.permits), self.probe_timeout, move || {
            probe.read_mounts()
        })
        .await
        .map_err(|failure| {
            DeviceDiscoveryError(match failure {
                ProbeFailure::Saturated => {
                    "too many discovery probes are still running; try again later".to_owned()
                }
                ProbeFailure::TimedOut => "reading the mount table timed out".to_owned(),
                ProbeFailure::Panicked => "reading the mount table failed".to_owned(),
            })
        })??;

        let selected = select(&mounts, &self.excluded);
        let mut probes = JoinSet::new();
        for (index, entry) in selected.iter().cloned().enumerate() {
            let probe = Arc::clone(&self.probe);
            let permits = Arc::clone(&self.permits);
            let timeout = self.probe_timeout;
            probes.spawn(async move {
                let measured = run_probe(permits, timeout, move || probe.measure(&entry)).await;
                (index, measured.ok())
            });
        }
        let mut measurements = vec![None; selected.len()];
        while let Some(joined) = probes.join_next().await {
            // A task that cannot be joined leaves its mount unmeasured, which
            // reports it unavailable.
            if let Ok((index, measured)) = joined {
                measurements[index] = measured;
            }
        }
        Ok(selected
            .iter()
            .zip(measurements)
            .map(|(entry, measured)| describe(entry, measured))
            .collect())
    }
}

/// Reads the platform's mount table.
#[cfg(target_os = "linux")]
fn read_mounts() -> Result<Vec<MountEntry>, DeviceDiscoveryError> {
    let table = std::fs::read_to_string("/proc/mounts")
        .map_err(|error| DeviceDiscoveryError(format!("could not read /proc/mounts: {error}")))?;
    Ok(parse_proc_mounts(&table))
}

/// Other platforms expose no equivalent Record Store can read without extra
/// privileges, so discovery reports that rather than guessing.
#[cfg(not(target_os = "linux"))]
fn read_mounts() -> Result<Vec<MountEntry>, DeviceDiscoveryError> {
    Err(DeviceDiscoveryError(
        "mount discovery is implemented for Linux only; declare devices explicitly".to_owned(),
    ))
}

/// Parses `/proc/mounts` into entries.
#[must_use]
pub fn parse_proc_mounts(table: &str) -> Vec<MountEntry> {
    table
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let source = fields.next()?;
            let mount_point = fields.next()?;
            let filesystem = fields.next()?;
            let options = fields.next().unwrap_or_default();
            Some(MountEntry {
                source: source.to_owned(),
                // Octal escapes are how the kernel encodes spaces in a path.
                mount_point: PathBuf::from(unescape(mount_point)),
                filesystem: filesystem.to_owned(),
                options: options.split(',').map(str::to_owned).collect(),
            })
        })
        .collect()
}

/// Decodes the octal escapes the kernel writes into mount paths.
fn unescape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut bytes = value.bytes().peekable();
    while let Some(byte) = bytes.next() {
        if byte != b'\\' {
            out.push(byte as char);
            continue;
        }
        let digits: String = (0..3)
            .filter_map(|_| bytes.next().map(|b| b as char))
            .collect();
        match u8::from_str_radix(&digits, 8) {
            Ok(decoded) => out.push(decoded as char),
            Err(_) => {
                out.push('\\');
                out.push_str(&digits);
            }
        }
    }
    out
}

/// Reports whether a backing device is rotational, when Linux says so.
#[cfg(target_os = "linux")]
fn rotational_hint(source: &str) -> Option<bool> {
    // `/dev/sda1` is backed by `sda`, whose queue exposes the flag. Partition
    // digits are stripped; anything that is not a plain block path is unknown
    // rather than assumed.
    let name = source.strip_prefix("/dev/")?;
    let base = name.trim_end_matches(|character: char| character.is_ascii_digit());
    let base = base.strip_suffix('p').unwrap_or(base);
    let flag = std::fs::read_to_string(format!("/sys/block/{base}/queue/rotational")).ok()?;
    match flag.trim() {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    }
}

#[cfg(not(target_os = "linux"))]
fn rotational_hint(_source: &str) -> Option<bool> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mount(source: &str, point: &str, filesystem: &str, options: &str) -> MountEntry {
        MountEntry {
            source: source.to_owned(),
            mount_point: PathBuf::from(point),
            filesystem: filesystem.to_owned(),
            options: options.split(',').map(str::to_owned).collect(),
        }
    }

    fn measured(_path: &Path) -> (u64, u64) {
        (1_000, 400)
    }

    fn unknown_rotation(_source: &str) -> Option<bool> {
        None
    }

    /// Discovery must never propose the operating system's own filesystems.
    ///
    /// Offering the root filesystem as object storage is how a full disk takes
    /// the machine down with it, and offering tmpfs is offering RAM.
    #[test]
    fn system_and_memory_filesystems_are_never_proposed() {
        let mounts = vec![
            mount("/dev/sda1", "/", "ext4", "rw,relatime"),
            mount("/dev/sda2", "/boot", "ext4", "rw"),
            mount("/dev/sda3", "/boot/efi", "vfat", "rw"),
            mount("tmpfs", "/run", "tmpfs", "rw"),
            mount("proc", "/proc", "proc", "rw"),
            mount("sysfs", "/sys", "sysfs", "rw"),
            mount(
                "overlay",
                "/var/lib/docker/overlay2/x/merged",
                "overlay",
                "rw",
            ),
            mount("/dev/sdb1", "/mnt/data", "ext4", "rw,relatime"),
        ];

        let found = candidates(&mounts, &[], &measured, &unknown_rotation);
        let paths: Vec<_> = found
            .iter()
            .map(|device| device.current_path.clone())
            .collect();
        assert_eq!(paths, vec![PathBuf::from("/mnt/data")]);
    }

    /// A read-only mount would produce a device that fails on its first write.
    #[test]
    fn read_only_mounts_are_not_proposed() {
        let mounts = vec![
            mount("/dev/sdb1", "/mnt/archive", "ext4", "ro,relatime"),
            mount("/dev/sdc1", "/mnt/data", "ext4", "rw"),
        ];

        let found = candidates(&mounts, &[], &measured, &unknown_rotation);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].current_path, PathBuf::from("/mnt/data"));
    }

    /// Anything already in use is not a candidate, or an operator would be
    /// invited to declare the same storage twice.
    #[test]
    fn paths_already_in_use_are_excluded() {
        let mounts = vec![
            mount("/dev/sdb1", "/var/lib/record-store", "ext4", "rw"),
            mount("/dev/sdc1", "/mnt/nvme0", "ext4", "rw"),
            mount("/dev/sdd1", "/mnt/spare", "ext4", "rw"),
        ];
        let excluded = vec![
            PathBuf::from("/var/lib/record-store"),
            PathBuf::from("/mnt/nvme0"),
        ];

        let found = candidates(&mounts, &excluded, &measured, &unknown_rotation);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].current_path, PathBuf::from("/mnt/spare"));
    }

    /// The kind reflects what the platform actually reported. Guessing NVMe from
    /// a device name would be inventing a hardware fact.
    #[test]
    fn device_kind_follows_the_platform_and_is_unknown_otherwise() {
        let mounts = vec![mount("/dev/sdb1", "/mnt/data", "ext4", "rw")];

        let spinning = candidates(&mounts, &[], &measured, &|_| Some(true));
        assert_eq!(spinning[0].kind, DeviceKind::Hdd);
        assert_eq!(spinning[0].hardware.rotational, Some(true));

        let solid = candidates(&mounts, &[], &measured, &|_| Some(false));
        assert_eq!(solid[0].kind, DeviceKind::Ssd);

        let unknown = candidates(&mounts, &[], &measured, &unknown_rotation);
        assert_eq!(unknown[0].kind, DeviceKind::FilesystemDirectory);
        assert_eq!(unknown[0].hardware.rotational, None);
    }

    /// Discovery reports capacity but never health: nothing has inspected the
    /// hardware, and `Healthy` would be a reading nobody took.
    #[test]
    fn discovery_reports_capacity_but_never_invents_health() {
        let mounts = vec![mount("/dev/sdb1", "/mnt/data", "ext4", "rw")];
        let found = candidates(&mounts, &[], &measured, &unknown_rotation);

        assert_eq!(found[0].capacity.raw_bytes, 1_000);
        assert_eq!(found[0].capacity.available_bytes, 400);
        assert_eq!(found[0].health, DeviceHealth::Unknown);
        assert_eq!(found[0].hardware.temperature_celsius, None);
        assert_eq!(found[0].stable_hardware_identifier, None);
    }

    #[test]
    fn proc_mounts_are_parsed_including_escaped_paths() {
        let table = concat!(
            "/dev/sda1 / ext4 rw,relatime 0 0\n",
            "/dev/sdb1 /mnt/my\\040disk ext4 rw 0 0\n",
        );
        let parsed = parse_proc_mounts(table);

        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].filesystem, "ext4");
        assert!(parsed[0].options.contains(&"relatime".to_owned()));
        // A space in a mount path is escaped by the kernel; reading it literally
        // would silently address the wrong directory.
        assert_eq!(parsed[1].mount_point, PathBuf::from("/mnt/my disk"));
    }

    /// A probe whose measurements block until a separate thread releases them,
    /// counting how many blocking probes are running at once.
    struct GatedProbe {
        mounts: Vec<MountEntry>,
        state: std::sync::Mutex<GateState>,
        changed: std::sync::Condvar,
    }

    #[derive(Default)]
    struct GateState {
        released: bool,
        active: usize,
        peak: usize,
        finished: usize,
    }

    /// The longest a gated probe waits for release, so a regression that
    /// blocks the runtime fails the test instead of hanging it.
    const GATE_SAFETY_VALVE: Duration = Duration::from_secs(10);

    impl GatedProbe {
        fn new(mounts: Vec<MountEntry>) -> Arc<Self> {
            Arc::new(Self {
                mounts,
                state: std::sync::Mutex::new(GateState::default()),
                changed: std::sync::Condvar::new(),
            })
        }

        fn release(&self) {
            self.state.lock().unwrap().released = true;
            self.changed.notify_all();
        }

        fn active(&self) -> usize {
            self.state.lock().unwrap().active
        }

        fn peak(&self) -> usize {
            self.state.lock().unwrap().peak
        }

        fn finished(&self) -> usize {
            self.state.lock().unwrap().finished
        }

        /// Waits, without blocking the runtime, until `count` probes are held.
        async fn wait_for_active(&self, count: usize) {
            tokio::time::timeout(Duration::from_secs(5), async {
                while self.active() < count {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("probes never reached the gate");
        }
    }

    impl MountProbe for GatedProbe {
        fn read_mounts(&self) -> Result<Vec<MountEntry>, DeviceDiscoveryError> {
            Ok(self.mounts.clone())
        }

        fn measure(&self, _entry: &MountEntry) -> Measurement {
            let mut state = self.state.lock().unwrap();
            state.active += 1;
            state.peak = state.peak.max(state.active);
            let (mut state, _) = self
                .changed
                .wait_timeout_while(state, GATE_SAFETY_VALVE, |state| !state.released)
                .unwrap();
            state.active -= 1;
            state.finished += 1;
            Measurement {
                total_bytes: 1_000,
                available_bytes: 400,
                rotational: None,
            }
        }
    }

    fn data_mounts(count: usize) -> Vec<MountEntry> {
        (0..count)
            .map(|index| {
                mount(
                    &format!("/dev/sd{index}1"),
                    &format!("/mnt/data{index}"),
                    "ext4",
                    "rw",
                )
            })
            .collect()
    }

    /// A hung probe must not stall the runtime thread it was requested from.
    ///
    /// The default test runtime has a single thread; if discovery blocked it,
    /// the unrelated request could not run until the probe was released.
    #[tokio::test]
    async fn a_blocked_probe_does_not_block_the_runtime_thread() {
        let probe = GatedProbe::new(data_mounts(1));
        let discovery = Arc::new(MountDiscovery::with_probe(
            Vec::new(),
            Arc::clone(&probe) as Arc<dyn MountProbe>,
            DEFAULT_PROBE_LIMIT,
            Duration::from_secs(30),
        ));

        let running = tokio::spawn({
            let discovery = Arc::clone(&discovery);
            async move { discovery.discover().await }
        });
        probe.wait_for_active(1).await;

        let unrelated = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::task::yield_now().await;
            "served"
        })
        .await
        .expect("an unrelated request stalled behind discovery");
        assert_eq!(unrelated, "served");
        assert_eq!(
            probe.finished(),
            0,
            "the probe was released before the check"
        );

        // The probe is released from a thread other than the runtime's.
        let releaser = std::thread::spawn({
            let probe = Arc::clone(&probe);
            move || probe.release()
        });
        releaser.join().unwrap();

        let found = tokio::time::timeout(Duration::from_secs(5), running)
            .await
            .expect("discovery did not finish after release")
            .unwrap()
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].capacity.raw_bytes, 1_000);
    }

    /// Repeated discovery requests cannot occupy more blocking threads than the
    /// limit allows, and the work they were admitted for still completes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn concurrent_discovery_work_is_bounded() {
        const LIMIT: usize = 2;
        let probe = GatedProbe::new(data_mounts(3));
        let discovery = Arc::new(MountDiscovery::with_probe(
            Vec::new(),
            Arc::clone(&probe) as Arc<dyn MountProbe>,
            LIMIT,
            Duration::from_secs(30),
        ));

        let requests: Vec<_> = (0..4)
            .map(|_| {
                let discovery = Arc::clone(&discovery);
                tokio::spawn(async move { discovery.discover().await })
            })
            .collect();
        probe.wait_for_active(LIMIT).await;
        // Give the waiting requests every chance to exceed the limit.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(probe.active(), LIMIT);

        probe.release();
        for request in requests {
            let found = tokio::time::timeout(Duration::from_secs(5), request)
                .await
                .expect("admitted discovery did not finish")
                .unwrap()
                .unwrap();
            assert_eq!(found.len(), 3);
            assert!(
                found
                    .iter()
                    .all(|device| device.health == DeviceHealth::Unknown)
            );
        }
        assert_eq!(probe.peak(), LIMIT);
        assert_eq!(probe.finished(), 4 * 3);
    }

    /// A probe that misses its deadline reports the mount unavailable instead
    /// of holding the request, and keeps its slot until its thread returns.
    #[tokio::test]
    async fn a_timed_out_probe_reports_the_mount_unavailable_and_keeps_its_slot() {
        let probe = GatedProbe::new(data_mounts(1));
        let discovery = MountDiscovery::with_probe(
            Vec::new(),
            Arc::clone(&probe) as Arc<dyn MountProbe>,
            1,
            Duration::from_millis(100),
        );

        let found = tokio::time::timeout(Duration::from_secs(5), discovery.discover())
            .await
            .expect("discovery waited on a hung probe")
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].health, DeviceHealth::Unavailable);
        assert_eq!(found[0].capacity.raw_bytes, 0);
        assert_eq!(found[0].capacity.available_bytes, 0);

        // The abandoned probe is still blocked on its thread, so the only slot
        // is taken and a second request cannot start another probe.
        assert_eq!(probe.active(), 1);
        let refused = discovery.discover().await.unwrap_err();
        assert!(refused.0.contains("too many discovery probes"), "{refused}");

        probe.release();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(found) = discovery.discover().await
                    && found[0].health == DeviceHealth::Unknown
                {
                    return found;
                }
            }
        })
        .await
        .expect("the slot was never returned");
    }
}

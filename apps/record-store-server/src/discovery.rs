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
//! `statvfs` on an unreachable network share can hang indefinitely. Both run on
//! the blocking pool with a deadline, never on a runtime worker. Mount probes
//! also share a concurrency limit, and a mount is never probed again while an
//! earlier probe of it is still blocked.

use std::{
    collections::{BTreeSet, HashMap},
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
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
pub(crate) fn select(mounts: &[MountEntry], excluded: &[PathBuf]) -> Vec<MountEntry> {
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
pub(crate) struct Measurement {
    pub(crate) total_bytes: u64,
    pub(crate) available_bytes: u64,
    pub(crate) rotational: Option<bool>,
}

/// The result of trying to probe one mount.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProbeOutcome {
    Measured(Measurement),
    /// The mount failed or did not answer in time.
    Unreachable,
    /// Nobody looked at the mount: no probe slot was free, or another request
    /// is still probing it.
    NotProbed,
}

/// Describes one selected mount from the outcome of probing it.
pub(crate) fn describe(entry: &MountEntry, outcome: ProbeOutcome) -> DiscoveredDevice {
    let (total, available, rotational, health) = match outcome {
        // Nothing inspects hardware health, so a successful measurement is still
        // `Unknown`, not `Healthy`.
        ProbeOutcome::Measured(measured) => (
            measured.total_bytes,
            measured.available_bytes,
            measured.rotational,
            DeviceHealth::Unknown,
        ),
        ProbeOutcome::Unreachable => (0, 0, None, DeviceHealth::Unavailable),
        ProbeOutcome::NotProbed => (0, 0, None, DeviceHealth::Unknown),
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

/// The platform calls discovery depends on. Both may block, so they only ever
/// run on the blocking pool.
pub(crate) trait MountProbe: Send + Sync + 'static {
    fn read_mounts(&self) -> Result<Vec<MountEntry>, DeviceDiscoveryError>;

    /// Measures one mount, or `None` if the filesystem reported an error.
    fn measure(&self, entry: &MountEntry) -> Option<Measurement>;
}

/// The probe backed by the running system.
pub(crate) struct SystemProbe;

impl MountProbe for SystemProbe {
    fn read_mounts(&self) -> Result<Vec<MountEntry>, DeviceDiscoveryError> {
        read_mounts()
    }

    fn measure(&self, entry: &MountEntry) -> Option<Measurement> {
        let stats = fs2::statvfs(&entry.mount_point).ok()?;
        Some(Measurement {
            total_bytes: stats.total_space(),
            available_bytes: stats.available_space(),
            rotational: rotational_hint(&entry.source),
        })
    }
}

/// How many mount probes may occupy blocking threads at once.
pub(crate) const DEFAULT_PROBE_LIMIT: NonZeroUsize = NonZeroUsize::new(4).unwrap();

/// How long one probe, including waiting for a free slot, may take.
pub(crate) const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Marks a mount as being probed until dropped.
///
/// The guard moves into the blocking closure, so the mark is cleared only when
/// the system call actually returns: a mount that never answers is probed by at
/// most one thread, however many requests ask about it.
struct InFlight {
    probes: Arc<Mutex<HashMap<PathBuf, Instant>>>,
    path: PathBuf,
}

impl Drop for InFlight {
    fn drop(&mut self) {
        lock(&self.probes).remove(&self.path);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Runs `work` on the blocking pool and waits for it until `deadline`.
async fn run_blocking<T, F>(deadline: Instant, work: F) -> Option<T>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    match tokio::time::timeout_at(deadline, tokio::task::spawn_blocking(work)).await {
        Ok(Ok(value)) => Some(value),
        _ => None,
    }
}

/// Discovers mounted filesystems this node could store payloads on.
pub struct MountDiscovery {
    excluded: Vec<PathBuf>,
    prober: Arc<Prober>,
}

/// State shared by every probe a discovery starts.
struct Prober {
    probe: Arc<dyn MountProbe>,
    permits: Arc<Semaphore>,
    timeout: Duration,
    in_flight: Arc<Mutex<HashMap<PathBuf, Instant>>>,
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

    /// At most `probe_limit` mount probes run at once, and each gets
    /// `probe_timeout` from the moment it asks for a slot.
    pub(crate) fn with_probe(
        excluded: Vec<PathBuf>,
        probe: Arc<dyn MountProbe>,
        probe_limit: NonZeroUsize,
        probe_timeout: Duration,
    ) -> Self {
        Self {
            excluded,
            prober: Arc::new(Prober {
                probe,
                permits: Arc::new(Semaphore::new(probe_limit.get())),
                timeout: probe_timeout,
                in_flight: Arc::default(),
            }),
        }
    }
}

impl Prober {
    /// Claims `path` for probing, or says why it is not probed again.
    fn claim(&self, path: &Path) -> Result<InFlight, ProbeOutcome> {
        let mut in_flight = lock(&self.in_flight);
        if let Some(started) = in_flight.get(path) {
            // A probe older than the deadline has already missed it.
            return Err(if started.elapsed() >= self.timeout {
                ProbeOutcome::Unreachable
            } else {
                ProbeOutcome::NotProbed
            });
        }
        in_flight.insert(path.to_path_buf(), Instant::now());
        Ok(InFlight {
            probes: Arc::clone(&self.in_flight),
            path: path.to_path_buf(),
        })
    }

    async fn probe_mount(&self, entry: MountEntry) -> ProbeOutcome {
        let guard = match self.claim(&entry.mount_point) {
            Ok(guard) => guard,
            Err(outcome) => return outcome,
        };
        let deadline = Instant::now() + self.timeout;
        let Ok(Ok(permit)) =
            tokio::time::timeout_at(deadline, Arc::clone(&self.permits).acquire_owned()).await
        else {
            return ProbeOutcome::NotProbed;
        };
        let probe = Arc::clone(&self.probe);
        let measured = run_blocking(deadline, move || {
            // Released only when the system call returns, even after a timeout.
            let _held = (permit, guard);
            probe.measure(&entry)
        })
        .await;
        match measured {
            Some(Some(measurement)) => ProbeOutcome::Measured(measurement),
            _ => ProbeOutcome::Unreachable,
        }
    }
}

#[async_trait]
impl DeviceDiscovery for MountDiscovery {
    async fn discover(&self) -> Result<Vec<DiscoveredDevice>, DeviceDiscoveryError> {
        // Reading the mount table does not touch the filesystems, so it takes no
        // probe slot and the list stays available while slots are stuck.
        let probe = Arc::clone(&self.prober.probe);
        let mounts = run_blocking(Instant::now() + self.prober.timeout, move || {
            probe.read_mounts()
        })
        .await
        .ok_or_else(|| {
            DeviceDiscoveryError("reading the mount table failed or timed out".to_owned())
        })??;

        let selected = select(&mounts, &self.excluded);
        let mut probes = JoinSet::new();
        for (index, entry) in selected.iter().cloned().enumerate() {
            let prober = Arc::clone(&self.prober);
            probes.spawn(async move { (index, prober.probe_mount(entry).await) });
        }
        let mut outcomes = vec![ProbeOutcome::NotProbed; selected.len()];
        while let Some(joined) = probes.join_next().await {
            if let Ok((index, outcome)) = joined {
                outcomes[index] = outcome;
            }
        }
        Ok(selected
            .iter()
            .zip(outcomes)
            .map(|(entry, outcome)| describe(entry, outcome))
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

    fn measured(rotational: Option<bool>) -> ProbeOutcome {
        ProbeOutcome::Measured(Measurement {
            total_bytes: 1_000,
            available_bytes: 400,
            rotational,
        })
    }

    fn selected_paths(mounts: &[MountEntry], excluded: &[PathBuf]) -> Vec<PathBuf> {
        select(mounts, excluded)
            .into_iter()
            .map(|entry| entry.mount_point)
            .collect()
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

        assert_eq!(
            selected_paths(&mounts, &[]),
            vec![PathBuf::from("/mnt/data")]
        );
    }

    /// A read-only mount would produce a device that fails on its first write.
    #[test]
    fn read_only_mounts_are_not_proposed() {
        let mounts = vec![
            mount("/dev/sdb1", "/mnt/archive", "ext4", "ro,relatime"),
            mount("/dev/sdc1", "/mnt/data", "ext4", "rw"),
        ];

        assert_eq!(
            selected_paths(&mounts, &[]),
            vec![PathBuf::from("/mnt/data")]
        );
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

        assert_eq!(
            selected_paths(&mounts, &excluded),
            vec![PathBuf::from("/mnt/spare")]
        );
    }

    /// The kind reflects what the platform actually reported. Guessing NVMe from
    /// a device name would be inventing a hardware fact.
    #[test]
    fn device_kind_follows_the_platform_and_is_unknown_otherwise() {
        let entry = mount("/dev/sdb1", "/mnt/data", "ext4", "rw");

        let spinning = describe(&entry, measured(Some(true)));
        assert_eq!(spinning.kind, DeviceKind::Hdd);
        assert_eq!(spinning.hardware.rotational, Some(true));

        let solid = describe(&entry, measured(Some(false)));
        assert_eq!(solid.kind, DeviceKind::Ssd);

        let unknown = describe(&entry, measured(None));
        assert_eq!(unknown.kind, DeviceKind::FilesystemDirectory);
        assert_eq!(unknown.hardware.rotational, None);
    }

    /// Discovery reports capacity but never health: nothing has inspected the
    /// hardware, and `Healthy` would be a reading nobody took.
    #[test]
    fn discovery_reports_capacity_but_never_invents_health() {
        let found = describe(
            &mount("/dev/sdb1", "/mnt/data", "ext4", "rw"),
            measured(None),
        );

        assert_eq!(found.capacity.raw_bytes, 1_000);
        assert_eq!(found.capacity.available_bytes, 400);
        assert_eq!(found.health, DeviceHealth::Unknown);
        assert_eq!(found.hardware.temperature_celsius, None);
        assert_eq!(found.stable_hardware_identifier, None);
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

    /// A probe whose measurements of gated mounts block until released from
    /// another thread. Other mounts answer at once.
    struct GatedProbe {
        mounts: Vec<MountEntry>,
        gated: PathBuf,
        state: Mutex<GateState>,
        changed: std::sync::Condvar,
    }

    #[derive(Default)]
    struct GateState {
        released: bool,
        active: usize,
        peak: usize,
        started: usize,
    }

    /// Bounds how long a gated probe waits, so a regression fails instead of
    /// hanging the test run.
    const GATE_SAFETY_VALVE: Duration = Duration::from_secs(10);

    impl GatedProbe {
        /// Gates every mount.
        fn new(mounts: Vec<MountEntry>) -> Arc<Self> {
            Self::gating(mounts, "/")
        }

        /// Gates only mounts under `gated`.
        fn gating(mounts: Vec<MountEntry>, gated: &str) -> Arc<Self> {
            Arc::new(Self {
                mounts,
                gated: PathBuf::from(gated),
                state: Mutex::new(GateState::default()),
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

        /// How many gated probes have started.
        fn started(&self) -> usize {
            self.state.lock().unwrap().started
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

        fn measure(&self, entry: &MountEntry) -> Option<Measurement> {
            if entry.mount_point.starts_with(&self.gated) {
                let mut state = self.state.lock().unwrap();
                state.active += 1;
                state.started += 1;
                state.peak = state.peak.max(state.active);
                let (mut state, _) = self
                    .changed
                    .wait_timeout_while(state, GATE_SAFETY_VALVE, |state| !state.released)
                    .unwrap();
                state.active -= 1;
            }
            Some(Measurement {
                total_bytes: 1_000,
                available_bytes: 400,
                rotational: None,
            })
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

    fn limit(slots: usize) -> NonZeroUsize {
        NonZeroUsize::new(slots).unwrap()
    }

    fn health(found: &[DiscoveredDevice]) -> Vec<(PathBuf, DeviceHealth, u64)> {
        found
            .iter()
            .map(|device| {
                (
                    device.current_path.clone(),
                    device.health,
                    device.capacity.raw_bytes,
                )
            })
            .collect()
    }

    /// A hung probe must not stall the runtime thread discovery runs on.
    ///
    /// The default test runtime has a single thread, which this test body
    /// shares with the discovery task. `wait_for_active` can only return if
    /// that thread stays free while the probe is blocked.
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
        assert!(!running.is_finished());

        std::thread::spawn({
            let probe = Arc::clone(&probe);
            move || probe.release()
        })
        .join()
        .unwrap();

        let found = tokio::time::timeout(Duration::from_secs(5), running)
            .await
            .expect("discovery did not finish after release")
            .unwrap()
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].capacity.raw_bytes, 1_000);
    }

    /// Probes never occupy more blocking threads than the limit, and every
    /// admitted probe completes once released.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn concurrent_probes_are_bounded() {
        let probe = GatedProbe::new(data_mounts(5));
        let discovery = Arc::new(MountDiscovery::with_probe(
            Vec::new(),
            Arc::clone(&probe) as Arc<dyn MountProbe>,
            limit(2),
            Duration::from_secs(30),
        ));

        let first = tokio::spawn({
            let discovery = Arc::clone(&discovery);
            async move { discovery.discover().await }
        });
        probe.wait_for_active(2).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(probe.active(), 2);

        // A concurrent request does not probe the same mounts again; nobody
        // has a reading for them yet, so they are unknown, not unavailable.
        let second = discovery.discover().await.unwrap();
        assert!(
            health(&second)
                .iter()
                .all(|(_, health, bytes)| *health == DeviceHealth::Unknown && *bytes == 0)
        );

        probe.release();
        let found = tokio::time::timeout(Duration::from_secs(5), first)
            .await
            .expect("admitted probes did not finish")
            .unwrap()
            .unwrap();
        assert!(
            health(&found)
                .iter()
                .all(|(_, health, bytes)| *health == DeviceHealth::Unknown && *bytes == 1_000)
        );
        assert_eq!(probe.peak(), 2);
        assert_eq!(probe.started(), 5);
    }

    /// A probe that misses its deadline reports the mount unavailable instead
    /// of holding the request, and the mount is not probed again while that
    /// probe is still blocked.
    #[tokio::test]
    async fn a_timed_out_probe_is_unavailable_and_not_repeated() {
        let probe = GatedProbe::new(data_mounts(1));
        let discovery = MountDiscovery::with_probe(
            Vec::new(),
            Arc::clone(&probe) as Arc<dyn MountProbe>,
            limit(1),
            Duration::from_millis(100),
        );

        let found = tokio::time::timeout(Duration::from_secs(5), discovery.discover())
            .await
            .expect("discovery waited on a hung probe")
            .unwrap();
        assert_eq!(
            health(&found),
            vec![(PathBuf::from("/mnt/data0"), DeviceHealth::Unavailable, 0)]
        );

        probe.wait_for_active(1).await;
        let again = discovery.discover().await.unwrap();
        assert_eq!(again[0].health, DeviceHealth::Unavailable);
        assert_eq!(probe.started(), 1);

        probe.release();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let found = discovery.discover().await.unwrap();
                if found[0].health == DeviceHealth::Unknown && found[0].capacity.raw_bytes > 0 {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the mount was never probed again after its probe returned");
    }

    /// One permanently hung share must not take discovery down with it: it
    /// pins one thread, and every other mount keeps being measured.
    #[tokio::test]
    async fn one_hung_mount_does_not_starve_the_others() {
        let mounts = vec![
            mount("nfs:/export", "/mnt/nfs", "nfs4", "rw"),
            mount("/dev/sdb1", "/mnt/zdata", "ext4", "rw"),
        ];
        let probe = GatedProbe::gating(mounts, "/mnt/nfs");
        let discovery = MountDiscovery::with_probe(
            Vec::new(),
            Arc::clone(&probe) as Arc<dyn MountProbe>,
            DEFAULT_PROBE_LIMIT,
            Duration::from_millis(100),
        );

        for _ in 0..2 * DEFAULT_PROBE_LIMIT.get() {
            let found = discovery.discover().await.unwrap();
            assert_eq!(
                health(&found),
                vec![
                    (PathBuf::from("/mnt/nfs"), DeviceHealth::Unavailable, 0),
                    (PathBuf::from("/mnt/zdata"), DeviceHealth::Unknown, 1_000),
                ]
            );
        }
        assert_eq!(probe.started(), 1);
        probe.release();
    }

    /// A mount that never got a probe slot was not looked at, so it is
    /// unknown rather than unavailable.
    #[tokio::test]
    async fn a_mount_that_got_no_slot_is_unknown() {
        let probe = GatedProbe::new(data_mounts(2));
        let discovery = MountDiscovery::with_probe(
            Vec::new(),
            Arc::clone(&probe) as Arc<dyn MountProbe>,
            limit(1),
            Duration::from_millis(100),
        );

        let found = discovery.discover().await.unwrap();
        let mut seen: Vec<_> = found.iter().map(|device| device.health).collect();
        seen.sort_by_key(|health| format!("{health:?}"));
        assert_eq!(seen, vec![DeviceHealth::Unavailable, DeviceHealth::Unknown]);
        assert!(found.iter().all(|device| device.capacity.raw_bytes == 0));
        probe.release();
    }

    /// A filesystem that fails at once is as unreachable as one that hangs.
    #[tokio::test]
    async fn a_failed_measurement_is_unavailable() {
        struct FailingProbe;
        impl MountProbe for FailingProbe {
            fn read_mounts(&self) -> Result<Vec<MountEntry>, DeviceDiscoveryError> {
                Ok(data_mounts(1))
            }
            fn measure(&self, _entry: &MountEntry) -> Option<Measurement> {
                None
            }
        }
        let discovery = MountDiscovery::with_probe(
            Vec::new(),
            Arc::new(FailingProbe),
            DEFAULT_PROBE_LIMIT,
            DEFAULT_PROBE_TIMEOUT,
        );

        let found = discovery.discover().await.unwrap();
        assert_eq!(found[0].health, DeviceHealth::Unavailable);
        assert_eq!(found[0].capacity.raw_bytes, 0);
    }
}

use crate::admission::{HostMemory, boot_mib};
use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use ferrodroid_core::backend::{MemorySource, ProtectionState, ProtectionStatus};
use ferrodroid_core::{
    BackendKind, EmulatorBackend, FerroPaths, InstanceConfig, InstanceMetrics, InstanceState,
    InstanceStatus, ResourceLimits, validation,
};
use ferrodroid_images::{ImageStore, TemplateStore};
use nix::errno::Errno;
use nix::fcntl::OFlag;
use nix::mount::{MntFlags, MsFlags, mount, umount2};
use nix::sched::{CloneFlags, unshare};
use nix::sys::signal::{Signal, kill};
use nix::sys::wait::{WaitStatus, waitpid};
use nix::unistd::{ForkResult, Pid, fork, pivot_root, sethostname};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tracing::{info, warn};

use crate::cgroups::coverage::{self, GuestSample, GuestTarget, LimitFiles, ScanDepth};
use crate::cgroups::{self, InstanceCgroup};
use crate::overload::{Detector, Sample};
use crate::recovery::{self, Evidence, Leftover, OwnershipRecord, RecordStore};
use crate::{binderfs, net, overlayfs, props};

mod protection;

use protection::{OverloadJudge, Protection, spawn_overload_monitor};

/// Number of distinct container IPs (`10.177.0.<slot % 250 + 2>`); slots that share an IP
/// share one reservation.
const IP_SLOT_COUNT: u16 = 250;

// ---------------------------------------------------------------------------------------------
// Process identity
// ---------------------------------------------------------------------------------------------

/// A PID plus its kernel start time, so a recycled PID is never mistaken for the container.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ProcIdentity {
    pub pid: u32,
    pub start_ticks: u64,
}

impl ProcIdentity {
    /// Reads `/proc/<pid>/stat`; `None` if the process is gone, a zombie or unreadable.
    pub(crate) fn capture(proc_root: &Path, pid: u32) -> Option<Self> {
        let stat = std::fs::read_to_string(proc_root.join(pid.to_string()).join("stat")).ok()?;
        let (state, start_ticks) = parse_proc_stat(&stat)?;
        if matches!(state, 'Z' | 'X' | 'x') {
            return None;
        }
        Some(Self { pid, start_ticks })
    }

    pub(crate) fn is_alive(&self, proc_root: &Path) -> bool {
        Self::capture(proc_root, self.pid).is_some_and(|now| now == *self)
    }
}

/// Returns `(state, starttime)` from a `/proc/<pid>/stat` line. The command name may contain
/// spaces and parentheses, so parsing starts after the last `)`.
pub(crate) fn parse_proc_stat(stat: &str) -> Option<(char, u64)> {
    let rest = &stat[stat.rfind(')')? + 1..];
    let mut fields = rest.split_whitespace();
    let state = fields.next()?.chars().next()?;
    // Field 3 is the state, field 22 the start time: 18 more fields after field 4.
    let start_ticks = fields.nth(18)?.parse().ok()?;
    Some((state, start_ticks))
}

// ---------------------------------------------------------------------------------------------
// Host abstraction
// ---------------------------------------------------------------------------------------------

struct RootfsRequest {
    system_img: PathBuf,
    vendor_img: PathBuf,
    shared_base: PathBuf,
    extra_lowers: Vec<PathBuf>,
    upper: PathBuf,
    work: PathBuf,
    merged: PathBuf,
}

/// Keep the verified inodes open across fork until the bind mounts are installed.
/// A desktop socket may be renamed or replaced while a start waits for the slot.
struct DesktopSockets {
    display_name: String,
    wayland: std::fs::File,
    pulse: Option<std::fs::File>,
}

impl DesktopSockets {
    fn open(path: &str, peer_uid: u32) -> Result<Self> {
        let display_name =
            crate::validate::validate_wayland_socket(path, peer_uid).map_err(anyhow::Error::msg)?;
        let path = Path::new(&display_name);
        let wayland = Self::socket_file(path, (peer_uid != 0).then_some(peer_uid))?;
        let owner = wayland.metadata()?.uid();
        let pulse_path = path.with_file_name("pulse").join("native");
        let pulse = match Self::socket_file(&pulse_path, Some(owner)) {
            Ok(socket) => Some(socket),
            Err(err)
                if err
                    .downcast_ref::<io::Error>()
                    .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
            {
                None
            }
            Err(err) => {
                warn!(%err, "skipping unavailable audio socket");
                None
            }
        };
        Ok(Self {
            display_name,
            wayland,
            pulse,
        })
    }

    fn socket_file(path: &Path, owner: Option<u32>) -> Result<std::fs::File> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)?;
        let meta = file.metadata()?;
        if !meta.file_type().is_socket() || owner.is_some_and(|uid| meta.uid() != uid) {
            bail!("invalid desktop socket type or owner at {}", path.display());
        }
        Ok(file)
    }

    fn fd_path(file: &std::fs::File) -> String {
        format!("/proc/self/fd/{}", file.as_raw_fd())
    }

    /// An inherited file still references the parent's mount. MS_BIND needs a
    /// source on a mount in the child's namespace. Reopen there and compare
    /// against the still-pinned inode before using the child-local descriptor.
    fn reopen_for_mount(path: &Path, pinned: &std::fs::File) -> Result<std::fs::File> {
        let expected = pinned.metadata()?;
        let local = Self::socket_file(path, Some(expected.uid()))?;
        let actual = local.metadata()?;
        if (actual.dev(), actual.ino()) != (expected.dev(), expected.ino()) {
            bail!("desktop socket changed before mount: {}", path.display());
        }
        Ok(local)
    }
}

struct ContainerSpawnSpec {
    instance_id: String,
    rootfs_mount: PathBuf,
    data_dir: PathBuf,
    binderfs_mount: PathBuf,
    props_file: PathBuf,
    desktop: Option<DesktopSockets>,
}

/// Every privileged side effect of the lifecycle. Release operations must be idempotent:
/// releasing something that is already gone succeeds. The production implementation is
/// `LinuxHost`; tests substitute simulated resources.
trait ContainerHost: Send + Sync + 'static {
    fn check_privileges(&self) -> Result<()>;
    fn host_memory(&self) -> Result<HostMemory>;
    fn ensure_not_orphaned(&self, instance_id: &str) -> Result<()>;
    fn resolve_image(&self, image_name: &str) -> Result<(PathBuf, PathBuf)>;
    fn mount_layered_data(
        &self,
        base: &Path,
        upper: &Path,
        work: &Path,
        merged: &Path,
    ) -> Result<()>;
    fn unmount_layered_data(&self, merged: &Path) -> Result<()>;
    fn mount_rootfs(&self, request: &RootfsRequest) -> Result<()>;
    fn unmount_rootfs(&self, merged: &Path) -> Result<()>;
    fn setup_binderfs(&self, mount_point: &Path) -> Result<()>;
    fn teardown_binderfs(&self, mount_point: &Path) -> Result<()>;
    fn create_cgroup(&self, instance_id: &str, limits: &ResourceLimits) -> Result<()>;
    fn remove_cgroup(&self, instance_id: &str) -> Result<()>;
    fn kill_cgroup(&self, instance_id: &str) -> Result<()>;
    fn set_frozen(&self, instance_id: &str, frozen: bool) -> Result<()>;
    fn is_frozen(&self, instance_id: &str) -> bool;
    /// The freezer state the kernel confirms, or `None` when it cannot be read.
    fn frozen_state(&self, instance_id: &str) -> Option<bool>;
    /// A freeze of the instance cgroup is requested, confirmed or not.
    fn freeze_requested(&self, instance_id: &str) -> Option<bool>;
    /// Only a confirmed thaw with no pending freeze permits helper startup.
    fn freezer_active(&self, id: &str) -> Option<bool> {
        Some(self.frozen_state(id)? || self.freeze_requested(id)?)
    }
    /// `nsenter` into the guest of `pid`. The helper joins the instance cgroup before exec,
    /// so it hangs if that cgroup is frozen: start it only through `Inner::launch_helper`.
    fn guest_helper(&self, instance_id: &str, pid: u32) -> Result<tokio::process::Command>;
    fn spawn_init(&self, spec: &ContainerSpawnSpec, timeout: Duration) -> Result<ProcIdentity>;
    fn pid_namespace(&self, process: &ProcIdentity) -> Option<PathBuf>;
    fn attach_network(&self, config: &InstanceConfig, pid: u32) -> Result<()>;
    fn detach_network(&self, slot: u16) -> Result<()>;
    fn is_alive(&self, process: &ProcIdentity) -> bool;
    fn signal(&self, process: &ProcIdentity, signal: Signal) -> Result<()>;
    fn namespace_busy(&self, namespace: &Path) -> bool;
    /// One pass over `/proc` for every running guest: PSS, CPU time and cgroup membership.
    fn sample_guests(&self, targets: &[GuestTarget]) -> HashMap<PathBuf, GuestSample>;
    /// Cheap membership check of one guest around a freeze. Also lists the instance cgroup,
    /// so a process that does not belong to the guest is never frozen along with it.
    fn scan_membership(&self, instance_id: &str, namespace: &Path) -> GuestSample;
    /// Limit files of the instance cgroup as the kernel reports them.
    fn read_limits(&self, instance_id: &str) -> LimitFiles;
    fn memory_current_bytes(&self, instance_id: &str) -> Option<u64>;
    fn cpu_usage_usec(&self, instance_id: &str) -> u64;
    /// Cheap overload counters of one running guest, without a sweep over `/proc`.
    fn overload_sample(&self, instance_id: &str, namespace: &Path) -> Result<Sample>;
    /// A fresh overload policy for one guest generation.
    fn overload_judge(&self) -> Box<dyn OverloadJudge> {
        Box::new(Detector::default())
    }
    /// What remains on the host of a guest this daemon does not own: the recorded `init`,
    /// a populated cgroup and mounts below `instance_runtime_dir`. Must not change anything.
    fn leftover_evidence(
        &self,
        instance_id: &str,
        instance_runtime_dir: &Path,
        init: Option<ProcIdentity>,
    ) -> Evidence;
    /// Android `init` needs its `/dev/input` FIFOs opened once after start.
    fn unblocks_input_fifos(&self) -> bool {
        false
    }
}

struct LinuxHost {
    images: ImageStore,
    proc_root: PathBuf,
}

impl LinuxHost {
    fn new(paths: FerroPaths) -> Self {
        Self {
            images: ImageStore::new(paths),
            proc_root: PathBuf::from("/proc"),
        }
    }
}

impl ContainerHost for LinuxHost {
    fn host_memory(&self) -> Result<HostMemory> {
        HostMemory::read(&self.proc_root)
    }

    fn check_privileges(&self) -> Result<()> {
        if !nix::unistd::geteuid().is_root() {
            bail!(
                "ferrodroidd must run with root privileges (or CAP_SYS_ADMIN/CAP_NET_ADMIN) to mount OverlayFS & binderfs"
            );
        }
        Ok(())
    }

    fn ensure_not_orphaned(&self, instance_id: &str) -> Result<()> {
        cgroups::ensure_not_orphaned(&InstanceCgroup::for_instance(instance_id))
    }

    fn resolve_image(&self, image_name: &str) -> Result<(PathBuf, PathBuf)> {
        let image = self.images.get_image(image_name).with_context(|| {
            format!("base image `{image_name}` not found — import or download an image first")
        })?;
        Ok((image.system_img, image.vendor_img))
    }

    fn mount_layered_data(
        &self,
        base: &Path,
        upper: &Path,
        work: &Path,
        merged: &Path,
    ) -> Result<()> {
        overlayfs::mount_layered_data(base, upper, work, merged)
    }

    fn unmount_layered_data(&self, merged: &Path) -> Result<()> {
        overlayfs::unmount_layered_data(merged)
    }

    fn mount_rootfs(&self, request: &RootfsRequest) -> Result<()> {
        overlayfs::mount_instance_rootfs(
            &request.system_img,
            &request.vendor_img,
            &request.shared_base,
            &request.extra_lowers,
            &request.upper,
            &request.work,
            &request.merged,
        )
        .map(|_| ())
    }

    fn unmount_rootfs(&self, merged: &Path) -> Result<()> {
        overlayfs::unmount_instance_rootfs(merged)
    }

    fn setup_binderfs(&self, mount_point: &Path) -> Result<()> {
        binderfs::setup_instance_binderfs(mount_point).map(|_| ())
    }

    fn teardown_binderfs(&self, mount_point: &Path) -> Result<()> {
        binderfs::teardown_instance_binderfs(mount_point)
    }

    fn create_cgroup(&self, instance_id: &str, limits: &ResourceLimits) -> Result<()> {
        InstanceCgroup::for_instance(instance_id).create_and_configure(limits)
    }

    fn remove_cgroup(&self, instance_id: &str) -> Result<()> {
        InstanceCgroup::for_instance(instance_id).remove()
    }

    fn kill_cgroup(&self, instance_id: &str) -> Result<()> {
        InstanceCgroup::for_instance(instance_id).kill_all()
    }

    fn set_frozen(&self, instance_id: &str, frozen: bool) -> Result<()> {
        InstanceCgroup::for_instance(instance_id).set_frozen(frozen)
    }

    fn is_frozen(&self, instance_id: &str) -> bool {
        InstanceCgroup::for_instance(instance_id).is_frozen()
    }

    fn frozen_state(&self, instance_id: &str) -> Option<bool> {
        let events = InstanceCgroup::for_instance(instance_id)
            .path
            .join("cgroup.events");
        cgroups::parse_cgroup_events(&std::fs::read_to_string(events).ok()?).frozen
    }

    fn freeze_requested(&self, instance_id: &str) -> Option<bool> {
        InstanceCgroup::for_instance(instance_id).freeze_requested()
    }

    fn guest_helper(&self, instance_id: &str, pid: u32) -> Result<tokio::process::Command> {
        guest_command(instance_id, pid)
    }

    fn spawn_init(&self, spec: &ContainerSpawnSpec, timeout: Duration) -> Result<ProcIdentity> {
        let procs = InstanceCgroup::for_instance(&spec.instance_id).procs_path();
        let pid = spawn_android_init(spec, &procs, timeout)?;
        ProcIdentity::capture(&self.proc_root, pid)
            .with_context(|| format!("Android init (pid {pid}) exited right after exec"))
    }

    fn pid_namespace(&self, process: &ProcIdentity) -> Option<PathBuf> {
        let link =
            std::fs::read_link(self.proc_root.join(process.pid.to_string()).join("ns/pid")).ok()?;
        // Re-check identity so the link cannot belong to a recycled PID.
        process.is_alive(&self.proc_root).then_some(link)
    }

    fn attach_network(&self, config: &InstanceConfig, pid: u32) -> Result<()> {
        net::attach_instance_network(
            config.network.slot,
            pid,
            &config.network.ip_address(),
            &config.device.mac_address,
        )
    }

    fn detach_network(&self, slot: u16) -> Result<()> {
        net::cleanup_instance_network(slot)
    }

    fn is_alive(&self, process: &ProcIdentity) -> bool {
        process.is_alive(&self.proc_root)
    }

    fn signal(&self, process: &ProcIdentity, signal: Signal) -> Result<()> {
        signal_process(&self.proc_root, process, signal)
    }

    fn namespace_busy(&self, namespace: &Path) -> bool {
        cgroups::namespace_has_processes(&self.proc_root, namespace)
    }

    fn sample_guests(&self, targets: &[GuestTarget]) -> HashMap<PathBuf, GuestSample> {
        coverage::scan_guests(&self.proc_root, targets, ScanDepth::Full, clock_ticks())
    }

    fn scan_membership(&self, instance_id: &str, namespace: &Path) -> GuestSample {
        let pids = InstanceCgroup::for_instance(instance_id).list_pids();
        let target = GuestTarget {
            namespace: namespace.to_path_buf(),
            cgroup: InstanceCgroup::proc_path(instance_id),
        };
        let mut sample =
            coverage::scan_guests(&self.proc_root, &[target], ScanDepth::Membership, 1)
                .remove(namespace)
                .unwrap_or_default();
        sample.foreign_in_cgroup =
            pids.map(|pids| coverage::count_foreign(&self.proc_root, namespace, &pids));
        sample
    }

    fn read_limits(&self, instance_id: &str) -> LimitFiles {
        InstanceCgroup::for_instance(instance_id).read_limit_files()
    }

    fn memory_current_bytes(&self, instance_id: &str) -> Option<u64> {
        InstanceCgroup::for_instance(instance_id).read_memory_current_bytes()
    }

    fn cpu_usage_usec(&self, instance_id: &str) -> u64 {
        InstanceCgroup::for_instance(instance_id).read_cpu_usage_usec()
    }

    fn overload_sample(&self, instance_id: &str, namespace: &Path) -> Result<Sample> {
        crate::overload::read_sample(
            &InstanceCgroup::for_instance(instance_id),
            &self.proc_root,
            namespace,
        )
    }

    fn leftover_evidence(
        &self,
        instance_id: &str,
        instance_runtime_dir: &Path,
        init: Option<ProcIdentity>,
    ) -> Evidence {
        recovery::probe(
            &recovery::ProbeRoots::host(),
            instance_id,
            instance_runtime_dir,
            init,
        )
    }

    fn unblocks_input_fifos(&self) -> bool {
        true
    }
}

/// Kernel clock ticks per second for `/proc/<pid>/stat` times.
fn clock_ticks() -> u64 {
    // SAFETY: sysconf takes no pointers and has no preconditions.
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    u64::try_from(ticks).ok().filter(|&t| t > 0).unwrap_or(100)
}

/// Signals exactly the recorded process. A pidfd pins the process, then the identity is
/// re-checked, so a recycled PID never receives the signal. A process that is already gone
/// counts as success.
fn signal_process(proc_root: &Path, process: &ProcIdentity, signal: Signal) -> Result<()> {
    let raw_pid = libc::pid_t::try_from(process.pid).context("PID out of range")?;
    // SAFETY: pidfd_open takes no pointers; the return value is checked below.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, raw_pid, 0) };
    if fd < 0 {
        let errno = Errno::last();
        if errno == Errno::ESRCH || !process.is_alive(proc_root) {
            return Ok(());
        }
        // Kernel without pidfd support: identity was checked right before kill.
        return match kill(Pid::from_raw(raw_pid), signal) {
            Ok(()) | Err(Errno::ESRCH) => Ok(()),
            Err(errno) => {
                Err(errno).with_context(|| format!("failed to send {signal} to pid {raw_pid}"))
            }
        };
    }
    let fd = i32::try_from(fd).context("pidfd out of range")?;
    // SAFETY: `fd` is a freshly opened descriptor owned by nobody else.
    let pidfd = unsafe { OwnedFd::from_raw_fd(fd) };
    if !process.is_alive(proc_root) {
        return Ok(());
    }
    // SAFETY: valid pidfd, null siginfo and zero flags as documented for pidfd_send_signal.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd.as_raw_fd(),
            signal as libc::c_int,
            std::ptr::null::<libc::siginfo_t>(),
            0u32,
        )
    };
    if rc < 0 {
        let errno = Errno::last();
        if errno != Errno::ESRCH {
            return Err(errno).with_context(|| format!("failed to send {signal} to pid {raw_pid}"));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Registry
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct Timing {
    /// Time between SIGTERM and escalation to SIGKILL for a graceful stop.
    stop_grace: Duration,
    /// Upper bound for the kernel to confirm a killed container is gone.
    kill_confirm: Duration,
    freeze_confirm: Duration,
    poll: Duration,
    exit_monitor: Duration,
    spawn_timeout: Duration,
    /// Cadence of the overload monitor of each running guest.
    overload_monitor: Duration,
    /// No overload observation for this long after a thaw.
    overload_grace: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            stop_grace: Duration::from_secs(3),
            kill_confirm: Duration::from_secs(10),
            freeze_confirm: Duration::from_secs(3),
            poll: Duration::from_millis(50),
            exit_monitor: Duration::from_secs(1),
            spawn_timeout: Duration::from_secs(30),
            overload_monitor: Duration::from_secs(2),
            overload_grace: Duration::from_secs(10),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Starting,
    Running,
    Stopping,
    /// Start rollback, stop or exit cleanup did not finish. The entry keeps its slot and the
    /// remaining resources until a later `stop` releases them.
    Failed,
}

impl Phase {
    fn label(self) -> &'static str {
        match self {
            Phase::Starting => "starting",
            Phase::Running => "running",
            Phase::Stopping => "stopping",
            Phase::Failed => "failed",
        }
    }
}

/// What an instance currently owns on the host. Fields are set right after acquisition and
/// cleared only after a confirmed release.
#[derive(Debug, Clone, Default)]
struct Resources {
    layered_data: Option<PathBuf>,
    rootfs: Option<PathBuf>,
    binderfs: Option<PathBuf>,
    props_file: Option<PathBuf>,
    cgroup: bool,
    network: Option<u16>,
    process: Option<ProcIdentity>,
    pid_namespace: Option<PathBuf>,
}

#[derive(Debug, Clone)]
struct Entry {
    config: InstanceConfig,
    reserved_at: Instant,
    generation: u64,
    phase: Phase,
    resources: Resources,
    wayland_socket: Option<String>,
    last_error: Option<String>,
    protection: Protection,
}

struct Snapshot {
    config: InstanceConfig,
    phase: Phase,
    process: Option<ProcIdentity>,
    pid_namespace: Option<PathBuf>,
    cgroup: bool,
    wayland_socket: Option<String>,
    protection: Option<ProtectionStatus>,
}

struct Inner {
    paths: FerroPaths,
    host: Arc<dyn ContainerHost>,
    timing: Timing,
    /// Short critical sections only; never held across `.await` or host I/O.
    registry: Mutex<HashMap<String, Entry>>,
    /// One async mutex per instance ID serializes start/stop/freeze/thaw/exit cleanup.
    op_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    next_generation: AtomicU64,
    /// Ownership records that let a later daemon run recognise guests it does not own.
    records: RecordStore,
    /// Identifies this daemon run in ownership records.
    token: String,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct OpGuard<'a> {
    inner: &'a Inner,
    id: String,
    guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl Drop for OpGuard<'_> {
    fn drop(&mut self) {
        self.guard.take();
        let mut locks = lock(&self.inner.op_locks);
        if locks
            .get(&self.id)
            .is_some_and(|mutex| Arc::strong_count(mutex) == 1)
        {
            locks.remove(&self.id);
        }
    }
}

/// Marks an entry `Failed` when a lifecycle operation ends while the entry is still
/// `Starting` or `Stopping`, for example because the operation panicked. The instance then
/// never stays stuck in a transitional phase, keeps what it still holds and can be released
/// with a later stop. Must not log: it may run while a panic unwinds.
struct PhaseGuard<'a> {
    inner: &'a Inner,
    id: &'a str,
    generation: u64,
}

impl Drop for PhaseGuard<'_> {
    fn drop(&mut self) {
        self.inner.with_entry(self.id, self.generation, |entry| {
            if matches!(entry.phase, Phase::Starting | Phase::Stopping) {
                entry.last_error = Some(format!(
                    "{} was interrupted before it finished; run stop to release what it acquired",
                    if entry.phase == Phase::Starting {
                        "start"
                    } else {
                        "stop"
                    }
                ));
                entry.phase = Phase::Failed;
            }
        });
    }
}

/// Linux shared-kernel container backend implementing `EmulatorBackend`.
/// Provides ultra-low RAM overhead (~200-400 MB idle) and native DMA-BUF GPU sharing.
///
/// Lifecycle guarantees:
/// - operations on one instance ID run strictly one after another;
/// - a network slot (and the IP derived from it) belongs to at most one instance from the
///   start request until its resources are confirmed released;
/// - a failed start rolls back everything it acquired; a stop only reports success once the
///   container's processes are gone and its mounts, cgroup and veth are released;
/// - an unexpected exit of Android `init` is detected and cleaned up the same way;
/// - an operation that is interrupted never leaves an instance `Starting` or `Stopping`;
/// - guests left by an earlier daemon run are never adopted or killed: while their
///   processes or mounts remain, conflicting operations fail with a recovery procedure.
pub struct LinuxContainerBackend {
    inner: Arc<Inner>,
}

impl LinuxContainerBackend {
    pub(crate) fn data_paths(&self) -> &FerroPaths {
        &self.inner.paths
    }

    pub fn new(paths: FerroPaths) -> Self {
        let host = Arc::new(LinuxHost::new(paths.clone()));
        Self::with_host(paths, host, Timing::default())
    }

    fn with_host(paths: FerroPaths, host: Arc<dyn ContainerHost>, timing: Timing) -> Self {
        Self {
            inner: Arc::new(Inner {
                records: RecordStore::new(&paths.runtime_dir),
                token: recovery::daemon_token(),
                paths,
                host,
                timing,
                registry: Mutex::new(HashMap::new()),
                op_locks: Mutex::new(HashMap::new()),
                next_generation: AtomicU64::new(1),
            }),
        }
    }

    /// Logs every guest an earlier daemon run left behind. They stay untouched.
    pub fn report_leftovers(&self) {
        match self.inner.scan_leftovers() {
            Ok(leftovers) => {
                for leftover in leftovers {
                    warn!(
                        instance = %leftover.id,
                        "{}",
                        leftover.blocked_message("guest from an earlier daemon run found")
                    );
                }
            }
            Err(reason) => warn!(
                "{}",
                recovery::scan_blocked_message(
                    "starting and listing instances are blocked",
                    &reason
                )
            ),
        }
    }

    pub async fn start_for_peer(
        &self,
        config: &InstanceConfig,
        wayland_socket: Option<&str>,
        peer_uid: u32,
    ) -> Result<InstanceStatus> {
        let inner = Arc::clone(&self.inner);
        let config = config.clone();
        let desktop = wayland_socket
            .map(|name| DesktopSockets::open(name, peer_uid))
            .transpose()?;
        detached(async move { inner.start(config, desktop).await }).await
    }

    pub async fn exec_in_instance(
        &self,
        instance_id: &str,
        args: &[String],
    ) -> Result<(i32, String, String)> {
        if args.is_empty() {
            bail!("exec command cannot be empty");
        }
        let inner = Arc::clone(&self.inner);
        let id = instance_id.to_string();
        let args = args.to_vec();
        // Detached: the operation lock must stay held until the helper has exec'd.
        let child = detached(async move {
            inner
                .launch_helper(&id, None, move |command| {
                    command
                        .args(args)
                        .env("PATH", "/system/bin:/vendor/bin:/sbin")
                        .env("ANDROID_ROOT", "/system")
                        .env("ANDROID_DATA", "/data")
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::piped())
                        .stderr(std::process::Stdio::piped());
                })
                .await
        })
        .await?;
        // Awaited without the operation lock, so stop and thaw stay responsive.
        let output = child
            .wait_with_output()
            .await
            .context("failed to invoke nsenter")?;

        let code = output.status.code().unwrap_or(-1);
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        Ok((code, stdout, stderr))
    }
}

/// Runs a lifecycle operation as its own task so a dropped RPC future can never abandon it
/// halfway (for example between acquiring and recording a mount).
async fn detached<T, F>(future: F) -> Result<T>
where
    T: Send + 'static,
    F: std::future::Future<Output = Result<T>> + Send + 'static,
{
    tokio::spawn(future)
        .await
        .map_err(|err| anyhow!("lifecycle task failed: {err}"))?
}

#[async_trait]
impl EmulatorBackend for LinuxContainerBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::LinuxContainer
    }

    async fn start(
        &self,
        config: &InstanceConfig,
        wayland_socket: Option<&str>,
    ) -> Result<InstanceStatus> {
        self.start_for_peer(config, wayland_socket, nix::unistd::geteuid().as_raw())
            .await
    }

    async fn stop(&self, instance_id: &str, force: bool) -> Result<()> {
        let inner = Arc::clone(&self.inner);
        let id = instance_id.to_string();
        detached(async move { inner.stop(id, force).await }).await
    }

    async fn freeze(&self, instance_id: &str) -> Result<()> {
        let inner = Arc::clone(&self.inner);
        let id = instance_id.to_string();
        detached(async move { inner.set_frozen(id, true).await }).await?;
        info!(instance = instance_id, "froze Android container (0% CPU)");
        Ok(())
    }

    async fn thaw(&self, instance_id: &str) -> Result<()> {
        let inner = Arc::clone(&self.inner);
        let id = instance_id.to_string();
        detached(async move { inner.set_frozen(id, false).await }).await?;
        info!(instance = instance_id, "thawed Android container");
        Ok(())
    }

    async fn status(&self, instance_id: &str) -> Result<InstanceStatus> {
        self.inner.status_of(instance_id).await
    }

    async fn list_statuses(&self) -> Result<Vec<InstanceStatus>> {
        let snapshots = self.inner.snapshots(None);
        let inner = Arc::clone(&self.inner);
        tokio::task::spawn_blocking(move || {
            // Fail closed: a list that might miss a guest would invite conflicting starts.
            let leftovers = inner.scan_leftovers().map_err(|reason| {
                anyhow!(recovery::scan_blocked_message(
                    "cannot list instances",
                    &reason
                ))
            })?;
            let mut statuses = inner.build_statuses(snapshots);
            for leftover in leftovers {
                if statuses.iter().all(|status| status.id != leftover.id) {
                    statuses.push(leftover_status(&leftover));
                }
            }
            statuses.sort_by(|a, b| a.id.cmp(&b.id));
            Ok(statuses)
        })
        .await
        .map_err(|err| anyhow!("status sampling failed: {err}"))?
    }
}

impl Inner {
    async fn lock_op(&self, id: &str) -> OpGuard<'_> {
        let mutex = {
            let mut locks = lock(&self.op_locks);
            Arc::clone(locks.entry(id.to_string()).or_default())
        };
        let guard = mutex.lock_owned().await;
        OpGuard {
            inner: self,
            id: id.to_string(),
            guard: Some(guard),
        }
    }

    fn with_entry<R>(
        &self,
        id: &str,
        generation: u64,
        f: impl FnOnce(&mut Entry) -> R,
    ) -> Option<R> {
        let mut registry = lock(&self.registry);
        registry
            .get_mut(id)
            .filter(|entry| entry.generation == generation)
            .map(f)
    }

    fn record(&self, id: &str, generation: u64, f: impl FnOnce(&mut Resources)) {
        self.with_entry(id, generation, |entry| f(&mut entry.resources));
    }

    fn phase_of(&self, id: &str, generation: u64) -> Option<Phase> {
        self.with_entry(id, generation, |entry| entry.phase)
    }

    fn remove_entry(&self, id: &str, generation: u64) {
        let mut registry = lock(&self.registry);
        if registry
            .get(id)
            .is_some_and(|entry| entry.generation == generation)
        {
            registry.remove(id);
        }
    }

    fn mark_failed(&self, id: &str, generation: u64, err: &anyhow::Error) {
        self.with_entry(id, generation, |entry| {
            entry.phase = Phase::Failed;
            entry.last_error = Some(format!("{err:#}"));
        });
    }

    fn phase_guard<'a>(&'a self, id: &'a str, generation: u64) -> PhaseGuard<'a> {
        PhaseGuard {
            inner: self,
            id,
            generation,
        }
    }

    fn instance_runtime_dir(&self, id: &str) -> PathBuf {
        self.paths.runtime_dir.join("instances").join(id)
    }

    /// Records that this daemon run owns `config.id` and, once spawned, its `init`.
    fn write_record(&self, config: &InstanceConfig, init: Option<ProcIdentity>) -> Result<()> {
        self.records
            .write(&OwnershipRecord::new(&self.token, config, init))
            .context("cannot record ownership of the instance for a later daemon run")
    }

    /// Forgets an instance whose resources are confirmed released.
    fn release_entry(&self, id: &str, generation: u64) {
        if let Err(err) = self.records.remove(id) {
            // The record holds nothing; a later daemon run drops it as stale.
            warn!(instance = id, err = %format!("{err:#}"), "could not remove ownership record");
        }
        self.remove_entry(id, generation);
    }

    /// Guest state of `id` left by an earlier daemon run, if any. With `prune`, a stale
    /// record of an earlier run is dropped once nothing of its guest remains; only callers
    /// holding the operation lock of `id` may prune. Blocking I/O.
    fn find_leftover(&self, id: &str, prune: bool) -> Option<Leftover> {
        if validate_instance_id(id).is_err() || lock(&self.registry).contains_key(id) {
            return None;
        }
        let (record, record_error) = match self.records.load(id) {
            Ok(record) => (record, None),
            Err(err) => (None, Some(err)),
        };
        // Ours without an entry: the release finished and only the file removal failed.
        if record.as_ref().is_some_and(|r| r.daemon == self.token) {
            return None;
        }
        // Anything not confirmed absent counts, with or without a record.
        let evidence = self.host.leftover_evidence(
            id,
            &self.instance_runtime_dir(id),
            record.as_ref().and_then(|r| r.init),
        );
        if evidence.is_empty() && record_error.is_none() {
            if record.is_some() && prune {
                match self.records.remove(id) {
                    Ok(()) => info!(
                        instance = id,
                        "dropped the ownership record of an earlier daemon run; nothing of its guest remains"
                    ),
                    Err(err) => {
                        warn!(instance = id, err = %format!("{err:#}"), "could not remove stale ownership record");
                    }
                }
            }
            return None;
        }
        Some(Leftover {
            id: id.to_string(),
            record,
            record_error,
            evidence,
        })
    }

    /// Leftovers of every instance recorded by an earlier daemon run. Fails if the records
    /// cannot all be enumerated. Blocking I/O.
    fn scan_leftovers(&self) -> Result<Vec<Leftover>, String> {
        Ok(self
            .records
            .ids()?
            .iter()
            .filter_map(|id| self.find_leftover(id, false))
            .collect())
    }

    async fn leftover_of(self: &Arc<Self>, id: &str, prune: bool) -> Result<Option<Leftover>> {
        let inner = Arc::clone(self);
        let id = id.to_string();
        tokio::task::spawn_blocking(move || inner.find_leftover(&id, prune))
            .await
            .map_err(|err| anyhow!("leftover check failed: {err}"))
    }

    /// The error for an operation on an instance this daemon has no entry for.
    async fn absent_error(self: &Arc<Self>, id: &str, action: &str, prune: bool) -> anyhow::Error {
        match self.leftover_of(id, prune).await {
            Ok(Some(leftover)) => anyhow!(leftover.blocked_message(action)),
            Ok(None) => anyhow!("instance `{id}` is not running"),
            Err(err) => err,
        }
    }

    /// Refuses a start that could collide with a guest left by an earlier daemon run.
    fn check_leftovers(&self, config: &InstanceConfig) -> Result<()> {
        let leftovers = self
            .scan_leftovers()
            .map_err(|reason| anyhow!(recovery::scan_blocked_message("cannot start", &reason)))?;
        if let Some(leftover) = self.find_leftover(&config.id, true) {
            bail!(leftover.blocked_message("cannot start"));
        }
        let key = slot_key(config.network.slot);
        for leftover in leftovers {
            if leftover.id == config.id {
                continue;
            }
            match leftover.slot() {
                Some(slot) if slot_key(slot) != key => {}
                Some(_) => bail!(leftover.blocked_message(&format!(
                    "cannot start instance `{}` on network slot {} (IP {})",
                    config.id,
                    config.network.slot,
                    config.network.ip_address()
                ))),
                None => bail!(leftover.blocked_message(&format!(
                    "cannot start instance `{}` while a network slot conflict cannot be ruled out",
                    config.id
                ))),
            }
        }
        Ok(())
    }

    /// Atomically claims the instance ID and its network slot.
    fn reserve(
        &self,
        config: &InstanceConfig,
        wayland_socket: Option<&str>,
        memory: HostMemory,
    ) -> Result<u64> {
        let mut registry = lock(&self.registry);
        if let Some(existing) = registry.get(&config.id) {
            if existing.phase == Phase::Failed {
                bail!(
                    "instance `{}` still holds resources from an earlier failure ({}); run stop to retry the cleanup first",
                    config.id,
                    existing.last_error.as_deref().unwrap_or("unknown error")
                );
            }
            match existing.resources.process {
                Some(process) => bail!(
                    "instance `{}` is already {} (pid {})",
                    config.id,
                    existing.phase.label(),
                    process.pid
                ),
                None => bail!(
                    "instance `{}` is already {}",
                    config.id,
                    existing.phase.label()
                ),
            }
        }

        let key = slot_key(config.network.slot);
        if let Some((owner, _)) = registry
            .iter()
            .find(|(_, entry)| slot_key(entry.config.network.slot) == key)
        {
            bail!(
                "network slot {} (IP {}) is already reserved by instance `{owner}`",
                config.network.slot,
                config.network.ip_address()
            );
        }

        // A start RPC returns before Android has finished booting. Cover clustered
        // launches as well as requests arriving concurrently from separate clients.
        let now = Instant::now();
        let pending = registry
            .values()
            .filter(|e| {
                e.phase == Phase::Starting
                    || (e.phase == Phase::Running
                        && now.duration_since(e.reserved_at) < Duration::from_secs(15))
            })
            .map(|e| boot_mib(&e.config.resources))
            .sum();
        memory.check(&config.resources, pending)?;
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
        registry.insert(
            config.id.clone(),
            Entry {
                config: config.clone(),
                reserved_at: now,
                generation,
                phase: Phase::Starting,
                resources: Resources::default(),
                wayland_socket: wayland_socket.map(str::to_string),
                last_error: None,
                protection: Protection::default(),
            },
        );
        Ok(generation)
    }

    async fn start(
        self: Arc<Self>,
        config: InstanceConfig,
        desktop: Option<DesktopSockets>,
    ) -> Result<InstanceStatus> {
        validate_instance_id(&config.id)?;
        validate_slot(config.network.slot)?;
        self.host.check_privileges()?;

        let id = config.id.clone();
        let _op = self.lock_op(&id).await;
        let inner = Arc::clone(&self);
        let checked = config.clone();
        let memory = tokio::task::spawn_blocking(move || {
            inner.check_leftovers(&checked)?;
            inner.host.host_memory()
        })
        .await
        .map_err(|err| anyhow!("guest startup checks failed: {err}"))??;
        let generation = self.reserve(
            &config,
            desktop.as_ref().map(|d| d.display_name.as_str()),
            memory,
        )?;
        let _phase = self.phase_guard(&id, generation);

        let worker = Arc::clone(&self);
        let outcome =
            tokio::task::spawn_blocking(move || worker.bring_up(&config, generation, desktop))
                .await
                .unwrap_or_else(|err| Err(anyhow!("container start task panicked: {err}")));

        match outcome {
            Ok(process) => {
                let namespace = self
                    .with_entry(&id, generation, |entry| {
                        entry.phase = Phase::Running;
                        entry.resources.pid_namespace.clone()
                    })
                    .flatten();
                if self.host.unblocks_input_fifos() {
                    spawn_input_unblocker(
                        &self,
                        id.clone(),
                        generation,
                        Duration::from_millis(400),
                    );
                }
                spawn_exit_monitor(&self, id.clone(), generation, process);
                spawn_overload_monitor(&self, id.clone(), generation, process, namespace);
                let status = self.status_of(&id).await?;
                info!(
                    instance = %id,
                    pid = process.pid,
                    ip = %status.ip_address,
                    "started FerroDroid Android container"
                );
                Ok(status)
            }
            Err(err) => {
                warn!(instance = %id, err = %format!("{err:#}"), "start failed, rolling back");
                match self.reclaim(&id, generation, true).await {
                    Ok(()) => {
                        self.release_entry(&id, generation);
                        Err(err.context(format!(
                            "failed to start instance `{id}`; all acquired resources were released"
                        )))
                    }
                    Err(rollback) => {
                        self.mark_failed(&id, generation, &rollback);
                        Err(err.context(format!(
                            "failed to start instance `{id}`; rollback incomplete ({rollback:#}), its network slot and remaining resources stay reserved until stop succeeds"
                        )))
                    }
                }
            }
        }
    }

    /// Acquires all host resources in order, recording each one as soon as it exists so a
    /// rollback (even after a panic) knows exactly what to release.
    fn bring_up(
        &self,
        config: &InstanceConfig,
        generation: u64,
        desktop: Option<DesktopSockets>,
    ) -> Result<ProcIdentity> {
        let id = config.id.as_str();
        self.write_record(config, None)?;
        self.host.ensure_not_orphaned(id)?;
        let layers = ferrodroid_images::lock_guest_layers(&self.paths)?;
        let (system_img, vendor_img) = self.host.resolve_image(&config.image_name)?;

        // Choose either Game-Template layered OverlayFS `/data` OR standalone `/data`.
        let data_dir = if let Some(template) = &config.data_template {
            let merged = self.paths.instance_data_merged(id);
            // Direct starts may be the first store access after an interrupted capture.
            // Keep the template stable from recovery through mounting the lower layer.
            TemplateStore::new(self.paths.clone())
                .with_data_base(template, |base| {
                    self.host.mount_layered_data(
                        base,
                        &self.paths.instance_data_upper(id),
                        &self.paths.instance_data_work(id),
                        &merged,
                    )
                })
                .with_context(|| format!("cannot prepare template `{template}` for `{id}`"))?;
            self.record(id, generation, |r| r.layered_data = Some(merged.clone()));
            merged
        } else {
            let standalone = self.paths.instance_data_dir(id);
            std::fs::create_dir_all(&standalone)
                .with_context(|| format!("failed to create {}", standalone.display()))?;
            standalone
        };

        // 1. Mount shared RO image + per-instance OverlayFS.
        let rootfs = self.paths.instance_rootfs_mount(id);
        let extra_lowers = select_translation_overlays(&self.paths, config);
        let houdini = extra_lowers.iter().any(|path| path.ends_with("libhoudini"));
        self.host.mount_rootfs(&RootfsRequest {
            system_img,
            vendor_img,
            shared_base: self
                .paths
                .runtime_dir
                .join("base-images")
                .join(&config.image_name),
            extra_lowers,
            upper: self.paths.instance_overlay_upper(id),
            work: self.paths.instance_overlay_work(id),
            merged: rootfs.clone(),
        })?;
        self.record(id, generation, |r| r.rootfs = Some(rootfs.clone()));
        drop(layers);

        // 2. Mount isolated private binderfs and allocate binder/hwbinder/vndbinder.
        let binder_mount = self.paths.instance_binderfs_mount(id);
        self.host.setup_binderfs(&binder_mount)?;
        self.record(id, generation, |r| r.binderfs = Some(binder_mount.clone()));

        // 3. Write per-instance Android properties to runtime dir; bind-mounted over
        //    `/vendor/waydroid.prop` inside the container (since `/vendor` is shared RO!).
        let inst_runtime = self.paths.runtime_dir.join("instances").join(id);
        std::fs::create_dir_all(&inst_runtime)
            .with_context(|| format!("failed to create {}", inst_runtime.display()))?;
        let props_file = inst_runtime.join("waydroid.prop");
        let wayland_fd = desktop
            .as_ref()
            .map(|d| DesktopSockets::fd_path(&d.wayland));
        let has_pulse = desktop.as_ref().is_some_and(|d| d.pulse.is_some());
        let android_props =
            props::build_android_props(config, wayland_fd.as_deref(), has_pulse, houdini);
        self.record(id, generation, |r| r.props_file = Some(props_file.clone()));
        props::write_props_file(&props_file, &android_props)?;

        // 4. Create cgroups v2 slice & resource limits (recorded first: creation may fail
        //    after the directory exists, and removing a missing cgroup is harmless).
        self.record(id, generation, |r| r.cgroup = true);
        self.host.create_cgroup(id, &config.resources)?;

        // 5. Spawn isolated Android container process inside new PID/Mount/UTS/IPC/Net
        //    namespaces. It joins the cgroup before /init executes.
        let process = self.host.spawn_init(
            &ContainerSpawnSpec {
                instance_id: id.to_string(),
                rootfs_mount: rootfs,
                data_dir,
                binderfs_mount: binder_mount,
                props_file,
                desktop,
            },
            self.timing.spawn_timeout,
        )?;
        let namespace = self.host.pid_namespace(&process);
        self.record(id, generation, |r| {
            r.process = Some(process);
            r.pid_namespace = namespace;
        });
        self.write_record(config, Some(process))?;

        // 6. Isolated network namespace. Failure is tolerated (headless instance); a partial
        //    veth is removed by `net` itself and the slot stays owned by this instance.
        self.record(id, generation, |r| r.network = Some(config.network.slot));
        if let Err(err) = self.host.attach_network(config, process.pid) {
            warn!(err = %format!("{err:#}"), instance = %id, "container network setup failed (continuing headless)");
        }

        if !self.host.is_alive(&process) {
            bail!("Android init (pid {}) exited during startup", process.pid);
        }
        Ok(process)
    }

    async fn stop(self: Arc<Self>, id: String, force: bool) -> Result<()> {
        let _op = self.lock_op(&id).await;
        let generation = lock(&self.registry).get_mut(&id).map(|entry| {
            entry.phase = Phase::Stopping;
            entry.generation
        });
        let Some(generation) = generation else {
            return Err(self.absent_error(&id, "cannot stop", true).await);
        };
        let _phase = self.phase_guard(&id, generation);

        match self.reclaim(&id, generation, force).await {
            Ok(()) => {
                self.release_entry(&id, generation);
                info!(instance = %id, "stopped and cleaned up Android container");
                Ok(())
            }
            Err(err) => {
                self.mark_failed(&id, generation, &err);
                Err(err.context(format!(
                    "instance `{id}` was not stopped cleanly; it keeps its network slot and remaining resources until a later stop succeeds"
                )))
            }
        }
    }

    /// Freezing is all or nothing: it is refused unless the instance cgroup holds exactly the
    /// guest's processes, and any failure after the request withdraws it again. Thawing never
    /// depends on coverage, so a guest can always be resumed.
    async fn set_frozen(self: Arc<Self>, id: String, frozen: bool) -> Result<()> {
        let _op = self.lock_op(&id).await;
        let verb = if frozen { "frozen" } else { "thawed" };
        let found = {
            let registry = lock(&self.registry);
            match registry.get(&id) {
                Some(entry) if entry.phase != Phase::Running || !entry.resources.cgroup => bail!(
                    "instance `{id}` is {} and cannot be {verb}",
                    entry.phase.label()
                ),
                Some(entry) => Some((
                    entry.generation,
                    entry.resources.process,
                    entry.resources.pid_namespace.clone(),
                )),
                None => None,
            }
        };
        let Some((generation, process, namespace)) = found else {
            let action = if frozen {
                "cannot freeze"
            } else {
                "cannot thaw"
            };
            return Err(self.absent_error(&id, action, true).await);
        };
        if !process.is_some_and(|p| self.host.is_alive(&p)) {
            bail!("instance `{id}` is not running (Android init has exited)");
        }
        if !frozen {
            self.thaw_confirmed(&id).await?;
            // A resume ends any overload decision and restarts its observation.
            let grace = self.timing.overload_grace;
            // Without a namespace no monitor could start. Keep its notice on thaw.
            if namespace.is_some() {
                self.with_entry(&id, generation, |entry| entry.protection.resumed(grace));
            }
            return Ok(());
        }

        let Some(namespace) = namespace else {
            bail!(
                "cannot freeze `{id}`: its PID namespace is unknown, so the processes the freezer would stop cannot be checked. Nothing was changed."
            );
        };
        self.freeze_exact(&id, &namespace).await?;
        self.with_entry(&id, generation, |entry| entry.protection.paused_manually());
        Ok(())
    }

    /// Freezes exactly the guest in `namespace` or nothing: refused unless the instance
    /// cgroup holds exactly the guest's processes, withdrawn again on any later failure.
    /// The caller holds the operation lock and has checked the generation.
    async fn freeze_exact(&self, id: &str, namespace: &Path) -> Result<()> {
        if let Some(reason) = self.freeze_blocker(id, namespace).await {
            bail!("cannot freeze `{id}`: {reason}. Nothing was changed.");
        }

        let failure = match self.host.set_frozen(id, true) {
            Err(err) => format!("{err:#}"),
            Ok(()) => {
                let confirmed = self
                    .wait_until(self.timing.freeze_confirm, || {
                        self.host.frozen_state(id) == Some(true)
                    })
                    .await;
                if !confirmed {
                    format!(
                        "the freeze was not confirmed within {:?}",
                        self.timing.freeze_confirm
                    )
                } else {
                    // A process may have left the instance cgroup while the freeze settled.
                    match self.freeze_blocker(id, namespace).await {
                        None => return Ok(()),
                        Some(reason) => format!("after freezing, {reason}"),
                    }
                }
            }
        };

        // Never leave a guest partly frozen behind an error.
        match self.thaw_confirmed(id).await {
            Ok(()) => bail!(
                "could not freeze `{id}`: {failure}. The freeze was withdrawn and the guest keeps running."
            ),
            Err(err) => bail!(
                "could not freeze `{id}`: {failure}. Withdrawing the freeze also failed ({err:#}), so the guest may be partially frozen. Run thaw for this instance, or stop it."
            ),
        }
    }

    async fn thaw_confirmed(&self, id: &str) -> Result<()> {
        self.host.set_frozen(id, false)?;
        let confirmed = self
            .wait_until(self.timing.freeze_confirm, || {
                self.host.freezer_active(id) == Some(false)
            })
            .await;
        if !confirmed {
            bail!(
                "instance `{id}` was not confirmed resumed within {:?} and may still be paused; run thaw again, or stop it",
                self.timing.freeze_confirm
            );
        }
        Ok(())
    }

    /// Starts a helper inside the guest (of exactly `generation`, if given). The helper
    /// joins the instance cgroup before exec and would hang in a frozen one, so the checks
    /// and the launch run under the operation lock that every freeze takes. The caller
    /// awaits the helper itself, without the lock.
    async fn launch_helper(
        self: &Arc<Self>,
        id: &str,
        generation: Option<u64>,
        configure: impl FnOnce(&mut tokio::process::Command) + Send,
    ) -> Result<tokio::process::Child> {
        let _op = self.lock_op(id).await;
        let found = {
            let registry = lock(&self.registry);
            match registry.get(id) {
                Some(entry) if generation.is_some_and(|g| g != entry.generation) => {
                    bail!("instance `{id}` was restarted")
                }
                Some(entry) if entry.phase != Phase::Running => {
                    bail!("instance `{id}` is {}", entry.phase.label())
                }
                Some(entry) => Some((
                    entry.resources.process,
                    entry.protection.state() == Some(ProtectionState::Paused),
                )),
                None => None,
            }
        };
        let Some((process, auto_paused)) = found else {
            return Err(self.absent_error(id, "cannot run a command", false).await);
        };
        if auto_paused {
            bail!(
                "instance `{id}` was paused automatically because of an overload; resume (thaw) it first, or stop it"
            );
        }
        let host = Arc::clone(&self.host);
        let probe_id = id.to_string();
        let (alive, frozen) = tokio::task::spawn_blocking(move || {
            (
                process.is_some_and(|p| host.is_alive(&p)),
                host.freezer_active(&probe_id),
            )
        })
        .await
        .map_err(|err| anyhow!("guest state check failed: {err}"))?;
        let Some(process) = process.filter(|_| alive) else {
            bail!("instance `{id}` init process is no longer alive");
        };
        match frozen {
            Some(false) => {}
            None => bail!(
                "cannot run a command in `{id}`: whether it is paused cannot be confirmed. Nothing was started; resume (thaw) it if its status shows it paused, or stop it"
            ),
            _ => bail!(
                "instance `{id}` is paused; resume (thaw) it first, then run the command again"
            ),
        }
        let mut command = self.host.guest_helper(id, process.pid)?;
        configure(&mut command);
        // `spawn` blocks until the helper has exec'd; keep that off the async workers.
        tokio::task::spawn_blocking(move || command.spawn())
            .await
            .map_err(|err| anyhow!("guest helper launch failed: {err}"))?
            .context("failed to invoke nsenter")
    }

    /// Why freezing the instance cgroup would not stop exactly this guest, if anything.
    /// A check that cannot run counts as a reason, so it never leaves a freeze in place.
    async fn freeze_blocker(&self, id: &str, namespace: &Path) -> Option<String> {
        let host = Arc::clone(&self.host);
        let id = id.to_string();
        let namespace = namespace.to_path_buf();
        tokio::task::spawn_blocking(move || host.scan_membership(&id, &namespace).freeze_blocker())
            .await
            .unwrap_or_else(|err| Some(format!("the coverage check failed ({err})")))
    }

    /// Stops the container process (if any) with confirmation, then releases every recorded
    /// resource. On error the entry keeps exactly the resources that are still held.
    async fn reclaim(self: &Arc<Self>, id: &str, generation: u64, force: bool) -> Result<()> {
        let Some(mut resources) = self.with_entry(id, generation, |e| e.resources.clone()) else {
            return Ok(());
        };
        if let Some(process) = resources.process {
            self.terminate(
                id,
                process,
                resources.pid_namespace.as_deref(),
                resources.cgroup,
                force,
            )
            .await?;
            resources.process = None;
            resources.pid_namespace = None;
            self.record(id, generation, |r| {
                r.process = None;
                r.pid_namespace = None;
            });
        }

        let worker = Arc::clone(self);
        let owned_id = id.to_string();
        let (remaining, errors) =
            tokio::task::spawn_blocking(move || worker.teardown(&owned_id, resources))
                .await
                .map_err(|err| anyhow!("teardown task failed: {err}"))?;
        self.record(id, generation, |r| *r = remaining);
        if errors.is_empty() {
            Ok(())
        } else {
            Err(anyhow!("cleanup incomplete: {}", errors.join("; ")))
        }
    }

    async fn terminate(
        &self,
        id: &str,
        process: ProcIdentity,
        namespace: Option<&Path>,
        has_cgroup: bool,
        force: bool,
    ) -> Result<()> {
        let host = &self.host;
        if host.is_alive(&process) {
            // SIGTERM needs a thaw, SIGKILL does not. Releasing a frozen crash
            // storm just before cgroup.kill lets it fork hundreds more helpers.
            if !force
                && has_cgroup
                && let Err(err) = host.set_frozen(id, false)
            {
                warn!(err = %format!("{err:#}"), instance = id, "could not thaw before stop");
            }

            let mut exited = false;
            if !force {
                if let Err(err) = host.signal(&process, Signal::SIGTERM) {
                    warn!(err = %format!("{err:#}"), instance = id, "SIGTERM failed, escalating");
                }
                exited = self
                    .wait_until(self.timing.stop_grace, || !host.is_alive(&process))
                    .await;
            }
            if !exited {
                if has_cgroup && let Err(err) = host.kill_cgroup(id) {
                    warn!(err = %format!("{err:#}"), instance = id, "cgroup.kill failed");
                }
                if let Err(err) = host.signal(&process, Signal::SIGKILL) {
                    warn!(err = %format!("{err:#}"), instance = id, "SIGKILL failed");
                }
                let dead = self
                    .wait_until(self.timing.kill_confirm, || !host.is_alive(&process))
                    .await;
                if !dead {
                    bail!(
                        "Android init (pid {}) is still alive {:?} after SIGKILL",
                        process.pid,
                        self.timing.kill_confirm
                    );
                }
            }
        }

        // PID 1 is gone, so the kernel kills the rest of the namespace. Wait for it.
        if let Some(namespace) = namespace {
            let mut empty = self
                .wait_until(self.timing.kill_confirm, || !host.namespace_busy(namespace))
                .await;
            if !empty && has_cgroup {
                let _ = host.kill_cgroup(id);
                empty = self
                    .wait_until(self.timing.kill_confirm, || !host.namespace_busy(namespace))
                    .await;
            }
            if !empty {
                bail!(
                    "processes remain in container PID namespace {}",
                    namespace.display()
                );
            }
        }
        Ok(())
    }

    /// Releases resources in reverse acquisition order. Returns what is still held plus one
    /// message per failure. Requires the container process to be gone.
    fn teardown(&self, id: &str, mut res: Resources) -> (Resources, Vec<String>) {
        let mut errors = Vec::new();
        let mut note = |what: &str, result: Result<()>| -> bool {
            match result {
                Ok(()) => true,
                Err(err) => {
                    errors.push(format!("{what}: {err:#}"));
                    false
                }
            }
        };

        if let Some(slot) = res.network
            && note("network", self.host.detach_network(slot))
        {
            res.network = None;
        }
        if res.cgroup && note("cgroup", self.host.remove_cgroup(id)) {
            res.cgroup = false;
        }
        if let Some(file) = &res.props_file {
            let removed = match std::fs::remove_file(file) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(err) => {
                    Err(err).with_context(|| format!("failed to remove {}", file.display()))
                }
            };
            if note("properties", removed) {
                res.props_file = None;
            }
        }
        if let Some(mount_point) = &res.binderfs
            && note("binderfs", self.host.teardown_binderfs(mount_point))
        {
            res.binderfs = None;
        }
        if let Some(merged) = &res.rootfs
            && note("rootfs", self.host.unmount_rootfs(merged))
        {
            res.rootfs = None;
        }
        if let Some(merged) = &res.layered_data
            && note("data", self.host.unmount_layered_data(merged))
        {
            res.layered_data = None;
        }

        if errors.is_empty() {
            overlayfs::remove_empty_mount_point(&self.paths.runtime_dir.join("instances").join(id));
        }
        (res, errors)
    }

    async fn wait_until(&self, timeout: Duration, mut done: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if done() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(self.timing.poll).await;
        }
    }

    async fn reclaim_after_exit(
        self: &Arc<Self>,
        id: &str,
        generation: u64,
        process: ProcIdentity,
    ) {
        let _op = self.lock_op(id).await;
        if self.phase_of(id, generation) != Some(Phase::Running) || self.host.is_alive(&process) {
            return;
        }
        warn!(
            instance = id,
            pid = process.pid,
            "Android init exited unexpectedly, releasing container resources"
        );
        self.with_entry(id, generation, |entry| entry.phase = Phase::Stopping);
        let _phase = self.phase_guard(id, generation);
        match self.reclaim(id, generation, true).await {
            Ok(()) => {
                self.release_entry(id, generation);
                info!(instance = id, "cleaned up after unexpected container exit");
            }
            Err(err) => {
                warn!(instance = id, err = %format!("{err:#}"), "cleanup after unexpected exit incomplete");
                self.mark_failed(id, generation, &err);
            }
        }
    }

    fn snapshots(&self, only: Option<&str>) -> Vec<Snapshot> {
        let registry = lock(&self.registry);
        let mut snapshots: Vec<Snapshot> = registry
            .values()
            .filter(|entry| only.is_none_or(|id| entry.config.id == id))
            .map(|entry| Snapshot {
                config: entry.config.clone(),
                phase: entry.phase,
                process: entry.resources.process,
                pid_namespace: entry.resources.pid_namespace.clone(),
                cgroup: entry.resources.cgroup,
                wayland_socket: entry.wayland_socket.clone(),
                protection: entry.protection.status.clone(),
            })
            .collect();
        drop(registry);
        snapshots.sort_by(|a, b| a.config.id.cmp(&b.config.id));
        snapshots
    }

    async fn status_of(self: &Arc<Self>, id: &str) -> Result<InstanceStatus> {
        let snapshots = self.snapshots(Some(id));
        if snapshots.is_empty() {
            return match self.leftover_of(id, false).await? {
                Some(leftover) => Ok(leftover_status(&leftover)),
                None => bail!("instance `{id}` is not active in daemon"),
            };
        }
        let inner = Arc::clone(self);
        tokio::task::spawn_blocking(move || inner.build_statuses(snapshots))
            .await
            .map_err(|err| anyhow!("status sampling failed: {err}"))?
            .pop()
            .ok_or_else(|| anyhow!("instance `{id}` is not active in daemon"))
    }

    /// Builds statuses from a registry snapshot with exactly one `/proc` scan for all
    /// instances (PSS, CPU time and cgroup membership). Runs outside the registry lock.
    fn build_statuses(&self, snapshots: Vec<Snapshot>) -> Vec<InstanceStatus> {
        let alive: Vec<bool> = snapshots
            .iter()
            .map(|s| s.process.is_some_and(|p| self.host.is_alive(&p)))
            .collect();
        let targets: Vec<GuestTarget> = snapshots
            .iter()
            .zip(&alive)
            .filter(|(_, alive)| **alive)
            .filter_map(|(s, _)| {
                Some(GuestTarget {
                    namespace: s.pid_namespace.clone()?,
                    cgroup: InstanceCgroup::proc_path(&s.config.id),
                })
            })
            .collect();
        let samples = if targets.is_empty() {
            HashMap::new()
        } else {
            self.host.sample_guests(&targets)
        };

        snapshots
            .into_iter()
            .zip(alive)
            .map(|(snap, alive)| {
                let id = snap.config.id.as_str();
                let running = alive && snap.phase == Phase::Running;
                let frozen = running && snap.cgroup && self.host.is_frozen(id);
                let state = match snap.phase {
                    Phase::Starting => InstanceState::Starting,
                    Phase::Stopping => InstanceState::Stopping,
                    Phase::Failed => InstanceState::Failed,
                    // Exited without a stop request; the exit monitor is releasing it.
                    Phase::Running if !alive => InstanceState::Failed,
                    // Also when only part of the guest is frozen, so thaw stays offered;
                    // `coverage.partially_frozen` tells the two apart.
                    Phase::Running if frozen => InstanceState::Frozen,
                    Phase::Running => InstanceState::Running,
                };
                let sample = snap.pid_namespace.as_ref().and_then(|ns| samples.get(ns));
                let (memory_current_bytes, memory_source) = if alive {
                    coverage::guest_memory(
                        sample,
                        snap.cgroup.then_some(|| self.host.memory_current_bytes(id)),
                    )
                } else {
                    (0, MemorySource::Unavailable)
                };
                let report = running.then(|| {
                    let limits = snap.cgroup.then(|| {
                        coverage::check_limits(&snap.config.resources, &self.host.read_limits(id))
                    });
                    coverage::build_coverage(sample, memory_source, frozen, limits)
                });
                InstanceStatus {
                    id: snap.config.id.clone(),
                    name: snap.config.name.clone(),
                    backend: BackendKind::LinuxContainer,
                    state,
                    recovery: None,
                    ip_address: snap.config.network.ip_address(),
                    adb_port: snap.config.network.adb_port(),
                    wayland_socket: snap.wayland_socket.clone(),
                    metrics: InstanceMetrics {
                        memory_current_bytes,
                        cpu_usage_usec: if snap.cgroup {
                            self.host.cpu_usage_usec(id)
                        } else {
                            0
                        },
                        pid: snap.process.filter(|_| alive).map(|p| p.pid),
                        current_fps: 0.0,
                        coverage: report.map(Box::new),
                        protection: snap
                            .protection
                            .filter(|_| snap.phase == Phase::Running)
                            .map(Box::new),
                    },
                }
            })
            .collect()
    }
}

/// Reports a guest left by an earlier daemon run as `Failed`: it exists, but this daemon
/// cannot control it.
fn leftover_status(leftover: &Leftover) -> InstanceStatus {
    let (name, ip_address, adb_port) = match &leftover.record {
        Some(record) => (
            record.config.name.clone(),
            record.config.network.ip_address(),
            record.config.network.adb_port(),
        ),
        None => (leftover.id.clone(), String::new(), 0),
    };
    InstanceStatus {
        id: leftover.id.clone(),
        name,
        backend: BackendKind::LinuxContainer,
        state: InstanceState::Failed,
        recovery: Some(leftover.blocked_message("Recovery needed")),
        ip_address,
        adb_port,
        wayland_socket: None,
        metrics: InstanceMetrics {
            pid: leftover.evidence.init,
            ..InstanceMetrics::default()
        },
    }
}

/// Watches one started generation of an instance and reclaims it if `init` dies without a
/// stop request. Holds only a weak reference so the backend can be dropped.
fn spawn_exit_monitor(inner: &Arc<Inner>, id: String, generation: u64, process: ProcIdentity) {
    let weak = Arc::downgrade(inner);
    let interval = inner.timing.exit_monitor;
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(interval).await;
            let Some(inner) = weak.upgrade() else {
                return;
            };
            if inner.phase_of(&id, generation) != Some(Phase::Running) {
                return;
            }
            if inner.host.is_alive(&process) {
                continue;
            }
            inner.reclaim_after_exit(&id, generation, process).await;
            return;
        }
    });
}

/// Android 13's `init` (`keychords.cpp`) watches `/dev/input` via inotify and opens
/// Waydroid's newly created `wl_*_events` FIFOs without O_NONBLOCK, pausing PID 1 in
/// `wait_for_partner`. Briefly opening the write end once the FIFOs appear unblocks `init`
/// automatically so every boot completes in ~6-9 seconds without intervention. Attempts
/// during an automatic pause must not exhaust the boot retry budget.
fn spawn_input_unblocker(inner: &Arc<Inner>, id: String, generation: u64, interval: Duration) {
    let weak = Arc::downgrade(inner);
    tokio::spawn(async move {
        let mut attempts = 0;
        while attempts < 20 {
            tokio::time::sleep(interval).await;
            let Some(inner) = weak.upgrade() else {
                return;
            };
            match inner.with_entry(&id, generation, |e| (e.phase, e.protection.state())) {
                Some((Phase::Running, Some(ProtectionState::Paused))) => continue,
                Some((Phase::Running, _)) => attempts += 1,
                _ => return,
            }
            let launched = inner
                .launch_helper(&id, Some(generation), |command| {
                    command.args([
                        "/system/bin/sh",
                        "-c",
                        "[ -p /dev/input/wl_touch_events ] && for p in /dev/input/wl_*_events; do (exec 3>\"$p\" &) ; done",
                    ]);
                })
                .await;
            drop(inner);
            let Ok(mut helper) = launched else {
                continue;
            };
            if helper.wait().await.is_ok_and(|status| status.success()) {
                info!(instance = %id, "unblocked Android init /dev/input FIFOs automatically");
                return;
            }
        }
    });
}

fn slot_key(slot: u16) -> u16 {
    slot % IP_SLOT_COUNT
}

/// Defensive repeat of the daemon-boundary check: the slot names the veth and the IP.
fn validate_slot(slot: u16) -> Result<()> {
    if !validation::SLOT_RANGE.contains(&slot) {
        bail!(
            "invalid network slot {slot}: must be within {}..={}",
            validation::SLOT_RANGE.start(),
            validation::SLOT_RANGE.end()
        );
    }
    Ok(())
}

/// Defensive repeat of the daemon-boundary check: the ID becomes part of cgroup, mount and
/// runtime paths.
fn validate_instance_id(id: &str) -> Result<()> {
    validation::validate_instance_id(id).map_err(|message| anyhow!(message))
}

/// Optional ARM64/ARM32 translation overlay (`libhoudini` preferred when configured,
/// falling back cleanly to `libndk_translation` or whichever overlay is installed).
fn select_translation_overlays(paths: &FerroPaths, config: &InstanceConfig) -> Vec<PathBuf> {
    if !config.enable_arm_translation {
        return Vec::new();
    }
    let wants_houdini = config
        .extra_props
        .get("ro.dalvik.vm.native.bridge")
        .map(|v| v.contains("houdini"))
        .unwrap_or(true);
    let houdini_overlay = paths.overlays_dir().join("libhoudini");
    let libndk_overlay = paths.overlays_dir().join("libndk_translation");

    let chosen = if wants_houdini && houdini_overlay.exists() {
        Some(houdini_overlay)
    } else if libndk_overlay.exists() {
        Some(libndk_overlay)
    } else if houdini_overlay.exists() {
        Some(houdini_overlay)
    } else {
        None
    };

    match chosen {
        Some(overlay) => vec![overlay],
        None => {
            warn!(
                "ARM translation enabled but neither libhoudini nor libndk_translation overlay is installed yet"
            );
            Vec::new()
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Container process
// ---------------------------------------------------------------------------------------------

/// Uses a double-fork + `unshare(CLONE_NEWPID | CLONE_NEWNS | CLONE_NEWUTS | CLONE_NEWIPC | CLONE_NEWNET)`
/// so Android `/init` runs as PID 1 inside its isolated namespace and `pivot_root`s cleanly.
///
/// The bootstrap child joins the instance cgroup before creating the PID namespace, so `/init`
/// and all descendants are limited and freezable from the start. It then creates a cgroup
/// namespace rooted at the instance cgroup: every cgroup Android creates (`uid_*/pid_*`)
/// stays below it, inside the task, memory and CPU limits, and the host hierarchy is hidden.
/// A close-on-exec status pipe confirms the exec: EOF without data means `/init` replaced the
/// child; otherwise the child reports its setup error and exits. Both waits are bounded by
/// `timeout`.
fn spawn_android_init(
    spec: &ContainerSpawnSpec,
    cgroup_procs: &Path,
    timeout: Duration,
) -> Result<u32> {
    // Pin the original procfs inode before creating the PID namespace. It
    // must stay live and on the same procfs mount for the comparison below.
    let parent_pid_max = std::fs::File::open(PID_MAX).ok();
    let procs = CString::new(cgroup_procs.as_os_str().as_bytes())
        .context("cgroup path contains a NUL byte")?;
    // Close-on-exec so helper processes spawned concurrently never keep these pipes open.
    let (pid_read, pid_write) =
        nix::unistd::pipe2(OFlag::O_CLOEXEC).context("failed to create PID pipe")?;
    let (status_read, status_write) =
        nix::unistd::pipe2(OFlag::O_CLOEXEC).context("failed to create exec status pipe")?;
    let deadline = Instant::now() + timeout;

    // SAFETY: Forking from an async process is only safe if the child performs minimal
    // async-signal-safe / pre-exec setup and exits via `_exit` or `execve`.
    match unsafe { fork().context("first fork failed")? } {
        ForkResult::Parent { child } => {
            drop(pid_write);
            drop(status_write);
            let mut buf = [0u8; 4];
            let read = match read_full(&pid_read, &mut buf, deadline) {
                Ok(read) => read,
                Err(err) => {
                    let _ = kill(child, Signal::SIGKILL);
                    let _ = waitpid(child, None);
                    bail!("container bootstrap did not report the /init PID: {err}");
                }
            };
            let bootstrap = waitpid(child, None);
            if read != buf.len() {
                bail!(
                    "container bootstrap exited before launching /init ({})",
                    describe_bootstrap_exit(bootstrap)
                );
            }
            let init_pid = u32::from_ne_bytes(buf);

            let mut message = Vec::new();
            match read_to_end_limited(&status_read, &mut message, deadline) {
                Ok(()) if message.is_empty() => Ok(init_pid),
                Ok(()) => bail!(
                    "container setup failed before exec of /init: {}",
                    String::from_utf8_lossy(&message).trim()
                ),
                Err(err) => {
                    if let Ok(raw) = i32::try_from(init_pid) {
                        let _ = kill(Pid::from_raw(raw), Signal::SIGKILL);
                    }
                    bail!("container setup did not reach exec of /init: {err}");
                }
            }
        }
        ForkResult::Child => {
            drop(pid_read);
            drop(status_read);
            if !attach_self_to_cgroup(&procs) {
                unsafe { libc::_exit(104) };
            }
            // Isolate namespaces BEFORE spawning the PID-1 grandchild. The cgroup namespace
            // must follow the cgroup join above: its root is the cgroup we are in right now.
            let flags = CloneFlags::CLONE_NEWPID
                | CloneFlags::CLONE_NEWNS
                | CloneFlags::CLONE_NEWUTS
                | CloneFlags::CLONE_NEWIPC
                | CloneFlags::CLONE_NEWNET
                | CloneFlags::CLONE_NEWCGROUP;
            if unshare(flags).is_err() {
                unsafe { libc::_exit(101) };
            }

            match unsafe { fork() } {
                Ok(ForkResult::Parent { child: init_pid }) => {
                    let pid_bytes = (init_pid.as_raw() as u32).to_ne_bytes();
                    let _ = nix::unistd::write(&pid_write, &pid_bytes);
                    drop(pid_write);
                    unsafe { libc::_exit(0) };
                }
                Ok(ForkResult::Child) => {
                    drop(pid_write);
                    // A successful exec replaces this process and closes the status pipe.
                    let Err(err) = (|| {
                        if let Some(parent) = parent_pid_max {
                            limit_android_pids(&parent)
                                .context("configuring private Android PID range")?;
                        }
                        container_child_exec(spec)
                    })();
                    let message = format!("{err:#}");
                    let _ = nix::unistd::write(&status_write, message.as_bytes());
                    unsafe { libc::_exit(102) };
                }
                Err(_) => unsafe { libc::_exit(103) },
            }
        }
    }
}

const PID_MAX: &str = "/proc/sys/kernel/pid_max";

/// Bionic's 32-bit recursive mutex owner is a 16-bit thread ID. Once
/// media services reach TID 65536, even their crash_dump32 can abort.
/// Linux 6.14+ gives pid_max its own inode in each PID namespace. Check
/// the actual descriptors *before* pivot_root or mounting a new /proc.
/// On kernels with a global pid_max both opens see the same pinned inode.
/// Never write in that case, or when isolation cannot be confirmed.
fn limit_android_pids(parent: &std::fs::File) -> io::Result<()> {
    use std::io::{Read, Seek, Write};
    if Pid::this().as_raw() != 1 {
        return Ok(());
    }
    // Check isolation before even requesting write access. Some deployments
    // have a read-only procfs. They can still use restart-loop protection.
    let before = parent.metadata()?;
    let private =
        |after: &std::fs::Metadata| before.dev() == after.dev() && before.ino() != after.ino();
    if !private(&std::fs::symlink_metadata(PID_MAX)?) {
        return Ok(());
    }
    let mut guest = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(PID_MAX)
    {
        Ok(file) => file,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::ReadOnlyFilesystem | io::ErrorKind::PermissionDenied
            ) =>
        {
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    if !private(&guest.metadata()?) {
        return Ok(());
    }
    let mut value = String::new();
    guest.read_to_string(&mut value)?;
    if value.trim().parse::<u32>().is_ok_and(|max| max > 65536) {
        guest.rewind()?;
        guest.write_all(b"65536\n")?;
    }
    Ok(())
}

fn describe_bootstrap_exit(status: nix::Result<WaitStatus>) -> String {
    match status {
        Ok(WaitStatus::Exited(_, 101)) => {
            "creating the PID, mount, UTS, IPC, network or cgroup namespace failed".to_string()
        }
        Ok(WaitStatus::Exited(_, 103)) => "forking /init failed".to_string(),
        Ok(WaitStatus::Exited(_, 104)) => "joining the instance cgroup failed".to_string(),
        Ok(other) => format!("{other:?}"),
        Err(errno) => format!("waitpid failed: {errno}"),
    }
}

/// Entering the guest namespaces does not move the helper into its cgroup.
/// Attach before nsenter can fork, so guest commands inherit the same task budget.
fn guest_command(instance_id: &str, pid: u32) -> Result<tokio::process::Command> {
    let mut command = tokio::process::Command::new("/usr/bin/nsenter");
    command
        .arg("-t")
        .arg(pid.to_string())
        .args(["-C", "-m", "-p", "-u", "-i", "-n", "--"]);
    constrain_helper(
        &mut command,
        &InstanceCgroup::for_instance(instance_id).procs_path(),
    )?;
    Ok(command)
}

fn constrain_helper(command: &mut tokio::process::Command, path: &Path) -> Result<()> {
    let procs = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: the post-fork closure only writes through async-signal-safe libc
    // calls and constructs a raw errno. It never mutates the daemon's cgroup.
    unsafe {
        command.pre_exec(move || {
            if attach_self_to_cgroup(&procs) {
                Ok(())
            } else {
                Err(io::Error::from_raw_os_error(libc::EIO))
            }
        });
    }
    Ok(())
}

/// Moves the calling process into a cgroup by writing `0` to its `cgroup.procs`.
/// Only async-signal-safe libc calls: this runs in a forked child of a threaded process.
fn attach_self_to_cgroup(procs: &CString) -> bool {
    // SAFETY: `procs` is a valid NUL-terminated path; the buffer is a static byte string.
    unsafe {
        let fd = libc::open(procs.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
        if fd < 0 {
            return false;
        }
        let written = libc::write(fd, b"0".as_ptr().cast(), 1);
        libc::close(fd);
        written == 1
    }
}

fn wait_readable(fd: &OwnedFd, deadline: Instant) -> io::Result<()> {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "timed out"));
        }
        let mut pfd = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let millis = i32::try_from(remaining.as_millis())
            .unwrap_or(i32::MAX)
            .max(1);
        // SAFETY: one valid pollfd for the duration of the call.
        let rc = unsafe { libc::poll(&mut pfd, 1, millis) };
        if rc > 0 {
            return Ok(());
        }
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }
}

fn read_some(fd: &OwnedFd, buf: &mut [u8], deadline: Instant) -> io::Result<usize> {
    wait_readable(fd, deadline)?;
    loop {
        match nix::unistd::read(fd.as_raw_fd(), buf) {
            Ok(n) => return Ok(n),
            Err(Errno::EINTR) => continue,
            Err(errno) => return Err(errno.into()),
        }
    }
}

/// Reads until `buf` is full or EOF; returns the number of bytes read.
fn read_full(fd: &OwnedFd, buf: &mut [u8], deadline: Instant) -> io::Result<usize> {
    let mut total = 0;
    while total < buf.len() {
        let n = read_some(fd, &mut buf[total..], deadline)?;
        if n == 0 {
            break;
        }
        total += n;
    }
    Ok(total)
}

/// Reads until EOF, keeping at most 4 KiB of the message.
fn read_to_end_limited(fd: &OwnedFd, out: &mut Vec<u8>, deadline: Instant) -> io::Result<()> {
    let mut chunk = [0u8; 512];
    loop {
        let n = read_some(fd, &mut chunk, deadline)?;
        if n == 0 {
            return Ok(());
        }
        if out.len() < 4096 {
            out.extend_from_slice(&chunk[..n]);
        }
    }
}

fn container_child_exec(spec: &ContainerSpawnSpec) -> Result<std::convert::Infallible> {
    // Prevent mount propagation back to host.
    mount(
        None::<&str>,
        "/",
        None::<&str>,
        MsFlags::MS_REC | MsFlags::MS_PRIVATE,
        None::<&str>,
    )?;

    let _ = sethostname(&spec.instance_id);

    // Ensure rootfs is a mount point for pivot_root.
    mount(
        Some(&spec.rootfs_mount),
        &spec.rootfs_mount,
        None::<&str>,
        MsFlags::MS_BIND | MsFlags::MS_REC,
        None::<&str>,
    )?;

    // Mount persistent /data directory inside container.
    let container_data = spec.rootfs_mount.join("data");
    std::fs::create_dir_all(&container_data)?;
    mount(
        Some(&spec.data_dir),
        &container_data,
        None::<&str>,
        MsFlags::MS_BIND,
        None::<&str>,
    )?;

    // Bind-mount per-instance properties over read-only `/vendor/waydroid.prop`.
    let vendor_prop_target = spec.rootfs_mount.join("vendor/waydroid.prop");
    if vendor_prop_target.exists() {
        mount(
            Some(&spec.props_file),
            &vendor_prop_target,
            None::<&str>,
            MsFlags::MS_BIND | MsFlags::MS_RDONLY,
            None::<&str>,
        )?;
    }

    // Security & Host-Safety: Neutralize any container init scripts that attempt to register
    // global kernel `binfmt_misc` rules (which are shared with the host kernel outside a userns).
    // Android ARM64/ARM32 APK translation runs in-process via `ro.dalvik.vm.native.bridge`
    // (`libhoudini.so` / `libndk_translation.so`) inside zygote without needing host binfmt_misc.
    for rel_rc in [
        "system/etc/init/houdini.rc",
        "system/etc/init/ndk_translation.rc",
    ] {
        let target = spec.rootfs_mount.join(rel_rc);
        if target.exists() {
            let _ = mount(
                Some(Path::new("/dev/null")),
                &target,
                None::<&str>,
                MsFlags::MS_BIND | MsFlags::MS_RDONLY,
                None::<&str>,
            );
        }
    }

    // Prepare /dev tmpfs + essential nodes + pts/shm/socket + isolated binderfs + GPU render node.
    let dev_dir = spec.rootfs_mount.join("dev");
    std::fs::create_dir_all(&dev_dir)?;
    mount(
        Some("tmpfs"),
        &dev_dir,
        Some("tmpfs"),
        MsFlags::MS_NOSUID,
        Some("mode=755,size=65536k"),
    )?;

    // Note: Do NOT pre-create `/dev/socket`, `/dev/kmsg`, `/dev/random`, or `/dev/urandom`!
    // Android 13 `FirstStageMain` creates those itself and aborts on EEXIST.
    // Pre-create `/dev/input` with mode 0777 so `hwcomposer.waydroid.so` (UID 1000) can create
    // its `wl_touch_events`, `wl_pointer_events`, and `wl_keyboard_events` FIFOs cleanly.
    for sub in ["pts", "shm", "input"] {
        std::fs::create_dir_all(dev_dir.join(sub))?;
    }
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(
            dev_dir.join("input"),
            std::fs::Permissions::from_mode(0o777),
        );
    }
    let _ = mount(
        Some("devpts"),
        &dev_dir.join("pts"),
        Some("devpts"),
        MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC,
        Some("newinstance,ptmxmode=0666,mode=0620"),
    );
    let _ = mount(
        Some("tmpfs"),
        &dev_dir.join("shm"),
        Some("tmpfs"),
        MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
        Some("mode=1777"),
    );
    let _ = std::os::unix::fs::symlink("pts/ptmx", dev_dir.join("ptmx"));

    for node in ["null", "zero", "full", "tty", "fuse"] {
        bind_file(&Path::new("/dev").join(node), &dev_dir.join(node))?;
    }
    bind_file(Path::new("/dev/null"), &dev_dir.join("console"))?;

    // Bind isolated per-instance binder nodes directly into /dev/{binder,hwbinder,vndbinder}.
    for binder_dev in binderfs::ANDROID_BINDER_DEVICES {
        bind_file(
            &spec.binderfs_mount.join(binder_dev),
            &dev_dir.join(binder_dev),
        )?;
    }

    // Bind-mount host GPU render node (/dev/dri/renderD128) for Zero-Copy Mesa acceleration.
    let host_render = Path::new("/dev/dri/renderD128");
    if host_render.exists() {
        let container_dri = dev_dir.join("dri");
        std::fs::create_dir_all(&container_dri)?;
        bind_file(host_render, &container_dri.join("renderD128"))?;
    }

    // Bind-mount private nested Wayland socket into `/run/xdg/wayland-0` and `/run/user/1000/wayland-0`,
    // plus host PipeWire/PulseAudio socket (`pulse/native`) so Android's `audio.primary.waydroid.so`
    // plays game sound directly through the host audio server.
    if let Some(desktop) = &spec.desktop {
        use std::os::unix::fs::PermissionsExt;
        let display = Path::new(&desktop.display_name);
        let local_wl = DesktopSockets::reopen_for_mount(display, &desktop.wayland)
            .context("could not reopen verified Wayland socket in child mount namespace")?;
        let host_wl = DesktopSockets::fd_path(&local_wl);
        for rel_dir in ["run/xdg", "run/user/1000"] {
            let wl_dir = spec.rootfs_mount.join(rel_dir);
            std::fs::create_dir_all(&wl_dir)?;
            let _ = std::fs::set_permissions(&wl_dir, std::fs::Permissions::from_mode(0o777));
            bind_file(Path::new(&host_wl), &wl_dir.join("wayland-0"))
                .with_context(|| format!("failed to bind Wayland socket under {rel_dir}"))?;
        }

        if let Some(pulse) = &desktop.pulse
            && let Ok(local_pulse) = DesktopSockets::reopen_for_mount(
                &display.with_file_name("pulse").join("native"),
                pulse,
            )
        {
            let host_pulse_sock = DesktopSockets::fd_path(&local_pulse);
            for rel_pulse in ["run/xdg/pulse", "run/user/1000/pulse"] {
                let pulse_dir = spec.rootfs_mount.join(rel_pulse);
                std::fs::create_dir_all(&pulse_dir)?;
                let _ =
                    std::fs::set_permissions(&pulse_dir, std::fs::Permissions::from_mode(0o777));
                let _ = bind_file(Path::new(&host_pulse_sock), &pulse_dir.join("native"));
            }
        }
    }

    // Pivot root into the Android rootfs.
    let old_root = spec.rootfs_mount.join(".old_root");
    std::fs::create_dir_all(&old_root)?;
    pivot_root(&spec.rootfs_mount, &old_root)?;
    std::env::set_current_dir("/")?;

    // Mount fresh /proc and /sys inside the new PID namespace.
    std::fs::create_dir_all("/proc")?;
    mount(
        Some("proc"),
        "/proc",
        Some("proc"),
        MsFlags::empty(),
        None::<&str>,
    )?;

    // HOST SAFETY GUARD: Never allow any container init script (e.g. houdini.rc / ndk.rc)
    // to write to the host kernel's global `/proc/sys/fs/binfmt_misc`. Android APKs/games use
    // ART's in-process `ro.dalvik.vm.native.bridge` (dlopen) and do not need host binfmt_misc.
    let _ = mount(
        Some("tmpfs"),
        "/proc/sys/fs/binfmt_misc",
        Some("tmpfs"),
        MsFlags::MS_RDONLY | MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC | MsFlags::MS_NODEV,
        Some("mode=0555,size=64k"),
    );
    // Also neutralize any stray `houdini.rc` inside the container rootfs so Android `init`
    // cannot mount a fresh `binfmt_misc` instance on top of our read-only guard.
    for rc in [
        "/system/etc/init/houdini.rc",
        "/system/etc/init/ndk_translation.rc",
    ] {
        let rc_path = Path::new(rc);
        if rc_path.exists() {
            let _ = mount(
                Some("/dev/null"),
                rc_path,
                None::<&str>,
                MsFlags::MS_BIND | MsFlags::MS_RDONLY,
                None::<&str>,
            );
        }
    }

    std::fs::create_dir_all("/sys")?;
    mount(
        Some("sysfs"),
        "/sys",
        Some("sysfs"),
        MsFlags::MS_RDONLY | MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC | MsFlags::MS_NODEV,
        None::<&str>,
    )?;
    // The only cgroup mount the daemon makes. Inside the cgroup namespace it shows the
    // instance cgroup as root, never the host hierarchy. Android may mount more hierarchies
    // itself (see its cgroups.json); those are namespaced the same way.
    mount(
        Some("cgroup2"),
        "/sys/fs/cgroup",
        Some("cgroup2"),
        MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC | MsFlags::MS_NODEV,
        None::<&str>,
    )
    .context("could not mount the guest's cgroup2 view")?;
    let own_cgroup = std::fs::read_to_string("/proc/self/cgroup")
        .context("could not read the guest's cgroup membership")?;
    let pids_max = std::fs::read_to_string("/sys/fs/cgroup/pids.max").ok();
    coverage::check_guest_cgroup_view(&own_cgroup, pids_max.as_deref())
        .map_err(|reason| anyhow!("refusing to boot without cgroup containment: {reason}"))?;

    // Detach old host root completely.
    umount2("/.old_root", MntFlags::MNT_DETACH)?;
    let _ = std::fs::remove_dir("/.old_root");

    // Exec Android /init (PID 1).
    let init_path = CString::new("/init")?;
    let argv = [init_path.clone()];
    let envp = [
        CString::new("PATH=/sbin:/system/sbin:/system/bin:/system/xbin:/vendor/bin")?,
        CString::new("ANDROID_ROOT=/system")?,
        CString::new("ANDROID_DATA=/data")?,
        CString::new("XDG_RUNTIME_DIR=/run/xdg")?,
        CString::new("WAYLAND_DISPLAY=wayland-0")?,
    ];

    nix::unistd::execve(&init_path, &argv, &envp).context("failed to execute Android /init")
}

fn bind_file(src: &Path, dst: &Path) -> Result<()> {
    if !src.exists() {
        return Ok(());
    }
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if !dst.exists() {
        let _ = std::fs::File::create(dst)?;
    }
    // Verify valid path bytes before mount.
    let _ = src.as_os_str().as_bytes();
    mount(Some(src), dst, None::<&str>, MsFlags::MS_BIND, None::<&str>)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overload::Decision;
    use ferrodroid_core::DevicePreset;
    use std::collections::HashSet;

    // -----------------------------------------------------------------------------------------
    // Simulated host
    // -----------------------------------------------------------------------------------------

    #[derive(Clone)]
    struct FakeProc {
        instance: String,
        start_ticks: u64,
        alive: bool,
        ignores_term: bool,
        ignores_kill: bool,
    }

    #[derive(Default)]
    struct FakeState {
        available_mib: Option<u64>,
        fail: HashSet<&'static str>,
        mounts: HashSet<PathBuf>,
        cgroups: HashSet<String>,
        frozen: HashSet<String>,
        networks: HashSet<u16>,
        procs: HashMap<u32, FakeProc>,
        next_pid: u32,
        signals: Vec<(u32, Signal)>,
        spawns: usize,
        spawning: HashMap<String, usize>,
        overlapping_spawn: bool,
        exit_on_start: bool,
        ignore_term: bool,
        ignore_kill: bool,
        pss_kb: HashMap<String, u64>,
        pss_scans: usize,
        /// Instances whose host state cannot be read.
        unreadable: HashSet<String>,
        /// Guest processes besides `init`, by the cgroup each is in (`None`: unreadable).
        members: HashMap<String, Vec<Option<String>>>,
        /// Instances whose cgroup also holds a process outside the guest.
        foreign: HashSet<String>,
        /// A guest process moves to this cgroup once the instance is frozen.
        escape_on_freeze: HashMap<String, String>,
        thaw_requests: usize,
        /// Instances whose freeze the kernel never confirms.
        freeze_stuck: HashSet<String>,
        /// Instances the status scan does not find.
        unscannable: HashSet<String>,
        limits: HashMap<String, ResourceLimits>,
        /// Limit files that differ from what was written.
        limit_files: HashMap<String, LimitFiles>,
        /// Overload counters by instance (default: an idle guest).
        overload: HashMap<String, Sample>,
        /// Instances whose overload counters cannot be read.
        overload_fail: HashSet<String>,
        overload_reads: HashMap<String, usize>,
        /// Membership checks; routine overload monitoring must not need any.
        membership_scans: usize,
        judges: usize,
        /// Instances whose freezer state cannot be read.
        freezer_unreadable: HashSet<String>,
        /// Guest helpers handed out for launch.
        helpers: usize,
    }

    #[derive(Default)]
    struct FakeHost {
        state: Mutex<FakeState>,
        spawn_delay: Duration,
        sample_delay: Duration,
        overload_delay: Duration,
        /// Use the production overload detector instead of `ScriptedJudge`.
        real_detector: bool,
        /// Host program standing in for `nsenter` (default `/usr/bin/echo`).
        helper_program: Option<&'static str>,
    }

    /// Warns from 4000 tasks and pauses on the second sample in a row with 8000 or more.
    #[derive(Default)]
    struct ScriptedJudge {
        high: u32,
    }

    impl OverloadJudge for ScriptedJudge {
        fn observe(&mut self, _now: Instant, sample: Sample) -> Decision {
            let tasks = sample.tasks;
            self.high = if tasks >= 8000 { self.high + 1 } else { 0 };
            match tasks {
                _ if self.high >= 2 => Decision::Pause(format!("{tasks} tasks near the limit")),
                4000.. => Decision::Warn(format!("{tasks} tasks")),
                _ => Decision::Healthy,
            }
        }
    }

    impl FakeHost {
        fn st(&self) -> MutexGuard<'_, FakeState> {
            lock(&self.state)
        }

        fn check(&self, step: &'static str) -> Result<()> {
            if self.st().fail.contains(step) {
                bail!("simulated {step} failure");
            }
            Ok(())
        }

        fn fail(&self, step: &'static str) {
            self.st().fail.insert(step);
        }

        fn heal(&self) {
            self.st().fail.clear();
        }

        fn kill_instance(&self, instance: &str) {
            for proc_ in self.st().procs.values_mut() {
                if proc_.instance == instance {
                    proc_.alive = false;
                }
            }
        }

        /// Adds a guest process in `cgroup` (`None`: its cgroup cannot be read).
        fn add_member(&self, instance: &str, cgroup: Option<&str>) {
            self.st()
                .members
                .entry(instance.to_string())
                .or_default()
                .push(cgroup.map(str::to_string));
        }

        /// Membership of a live guest: `init` in its own cgroup plus the extra members.
        fn guest_sample(st: &FakeState, instance: &str) -> GuestSample {
            let own = InstanceCgroup::proc_path(instance);
            let mut sample = GuestSample {
                inside: 1,
                ..GuestSample::default()
            };
            for member in st.members.get(instance).into_iter().flatten() {
                match member {
                    Some(path) if coverage::in_subtree(path, &own) => sample.inside += 1,
                    Some(path) => {
                        sample.outside += 1;
                        *sample.outside_cgroups.entry(path.clone()).or_default() += 1;
                    }
                    None => sample.unreadable += 1,
                }
            }
            sample
        }

        fn alive_count(&self) -> usize {
            self.st().procs.values().filter(|p| p.alive).count()
        }

        /// Asserts the simulated host is back at its baseline.
        fn assert_baseline(&self) {
            let st = self.st();
            assert!(st.mounts.is_empty(), "mounts left: {:?}", st.mounts);
            assert!(st.cgroups.is_empty(), "cgroups left: {:?}", st.cgroups);
            assert!(st.networks.is_empty(), "veths left: {:?}", st.networks);
            assert!(st.frozen.is_empty(), "frozen left: {:?}", st.frozen);
            assert!(st.procs.values().all(|p| !p.alive), "processes left");
        }
    }

    impl ContainerHost for FakeHost {
        fn host_memory(&self) -> Result<HostMemory> {
            let available = self.st().available_mib.unwrap_or(65536);
            HostMemory::parse(&format!(
                "MemTotal: 67108864 kB\nMemAvailable: {} kB",
                available * 1024
            ))
        }

        fn check_privileges(&self) -> Result<()> {
            Ok(())
        }

        fn ensure_not_orphaned(&self, _instance_id: &str) -> Result<()> {
            self.check("orphan")
        }

        fn resolve_image(&self, _image_name: &str) -> Result<(PathBuf, PathBuf)> {
            self.check("image")?;
            Ok(("/img/system.img".into(), "/img/vendor.img".into()))
        }

        fn mount_layered_data(
            &self,
            base: &Path,
            _u: &Path,
            _w: &Path,
            merged: &Path,
        ) -> Result<()> {
            assert!(base.is_dir() && base.ends_with("tpl/data-base"));
            self.check("data")?;
            self.st().mounts.insert(merged.to_path_buf());
            Ok(())
        }

        fn unmount_layered_data(&self, merged: &Path) -> Result<()> {
            self.check("unmount_data")?;
            self.st().mounts.remove(merged);
            Ok(())
        }

        fn mount_rootfs(&self, request: &RootfsRequest) -> Result<()> {
            self.check("rootfs")?;
            assert!(
                self.st().mounts.insert(request.merged.clone()),
                "double rootfs mount"
            );
            Ok(())
        }

        fn unmount_rootfs(&self, merged: &Path) -> Result<()> {
            self.check("unmount_rootfs")?;
            self.st().mounts.remove(merged);
            Ok(())
        }

        fn setup_binderfs(&self, mount_point: &Path) -> Result<()> {
            self.check("binderfs")?;
            self.st().mounts.insert(mount_point.to_path_buf());
            Ok(())
        }

        fn teardown_binderfs(&self, mount_point: &Path) -> Result<()> {
            self.check("unmount_binderfs")?;
            self.st().mounts.remove(mount_point);
            Ok(())
        }

        fn create_cgroup(&self, instance_id: &str, limits: &ResourceLimits) -> Result<()> {
            // Directory exists before limits fail, like a partial real creation.
            let mut st = self.st();
            st.cgroups.insert(instance_id.to_string());
            st.limits.insert(instance_id.to_string(), limits.clone());
            drop(st);
            self.check("cgroup")?;
            let violations =
                coverage::containment_violations(limits, &self.read_limits(instance_id));
            if !violations.is_empty() {
                bail!(
                    "refusing to boot without resource containment: {}",
                    violations.join("; ")
                );
            }
            Ok(())
        }

        fn remove_cgroup(&self, instance_id: &str) -> Result<()> {
            self.check("remove_cgroup")?;
            let mut st = self.st();
            if st
                .procs
                .values()
                .any(|p| p.alive && p.instance == instance_id)
            {
                bail!("cgroup busy");
            }
            st.cgroups.remove(instance_id);
            st.frozen.remove(instance_id);
            Ok(())
        }

        fn kill_cgroup(&self, instance_id: &str) -> Result<()> {
            for proc_ in self.st().procs.values_mut() {
                if proc_.instance == instance_id && !proc_.ignores_kill {
                    proc_.alive = false;
                }
            }
            Ok(())
        }

        fn set_frozen(&self, instance_id: &str, frozen: bool) -> Result<()> {
            self.check(if frozen { "freeze" } else { "thaw" })?;
            let mut st = self.st();
            if frozen {
                st.frozen.insert(instance_id.to_string());
                if let Some(path) = st.escape_on_freeze.remove(instance_id) {
                    st.members
                        .entry(instance_id.to_string())
                        .or_default()
                        .push(Some(path));
                }
            } else {
                st.thaw_requests += 1;
                st.frozen.remove(instance_id);
            }
            Ok(())
        }

        fn is_frozen(&self, instance_id: &str) -> bool {
            let st = self.st();
            st.frozen.contains(instance_id) && !st.freeze_stuck.contains(instance_id)
        }

        fn frozen_state(&self, instance_id: &str) -> Option<bool> {
            let unreadable = self.st().freezer_unreadable.contains(instance_id);
            (!unreadable).then(|| self.is_frozen(instance_id))
        }

        fn freeze_requested(&self, instance_id: &str) -> Option<bool> {
            Some(self.st().frozen.contains(instance_id))
        }

        fn guest_helper(&self, instance_id: &str, pid: u32) -> Result<tokio::process::Command> {
            let mut st = self.st();
            let init = st.procs.get(&pid);
            assert!(init.is_some_and(|p| p.alive && p.instance == instance_id));
            assert!(
                !st.frozen.contains(instance_id),
                "helper launched into a frozen cgroup"
            );
            st.helpers += 1;
            Ok(tokio::process::Command::new(
                self.helper_program.unwrap_or("/usr/bin/echo"),
            ))
        }

        fn spawn_init(
            &self,
            spec: &ContainerSpawnSpec,
            _timeout: Duration,
        ) -> Result<ProcIdentity> {
            self.check("spawn")?;
            {
                let mut st = self.st();
                assert!(
                    st.cgroups.contains(&spec.instance_id),
                    "spawn before cgroup"
                );
                let active = st.spawning.entry(spec.instance_id.clone()).or_default();
                *active += 1;
                if *active > 1 {
                    st.overlapping_spawn = true;
                }
            }
            std::thread::sleep(self.spawn_delay);
            let mut st = self.st();
            *st.spawning.get_mut(&spec.instance_id).unwrap() -= 1;
            st.spawns += 1;
            st.next_pid += 1;
            let pid = 1000 + st.next_pid;
            let fake = FakeProc {
                instance: spec.instance_id.clone(),
                start_ticks: u64::from(pid) * 7,
                alive: !st.exit_on_start,
                ignores_term: st.ignore_term,
                ignores_kill: st.ignore_kill,
            };
            let identity = ProcIdentity {
                pid,
                start_ticks: fake.start_ticks,
            };
            st.procs.insert(pid, fake);
            Ok(identity)
        }

        fn pid_namespace(&self, process: &ProcIdentity) -> Option<PathBuf> {
            Some(PathBuf::from(format!("pid:[{}]", process.pid)))
        }

        fn attach_network(&self, config: &InstanceConfig, _pid: u32) -> Result<()> {
            self.check("network")?;
            assert!(
                self.st().networks.insert(config.network.slot),
                "veth slot reused"
            );
            Ok(())
        }

        fn detach_network(&self, slot: u16) -> Result<()> {
            self.check("detach_network")?;
            self.st().networks.remove(&slot);
            Ok(())
        }

        fn is_alive(&self, process: &ProcIdentity) -> bool {
            self.st()
                .procs
                .get(&process.pid)
                .is_some_and(|p| p.alive && p.start_ticks == process.start_ticks)
        }

        fn signal(&self, process: &ProcIdentity, signal: Signal) -> Result<()> {
            let mut st = self.st();
            st.signals.push((process.pid, signal));
            if let Some(proc_) = st.procs.get_mut(&process.pid) {
                match signal {
                    Signal::SIGTERM if !proc_.ignores_term => proc_.alive = false,
                    Signal::SIGKILL if !proc_.ignores_kill => proc_.alive = false,
                    _ => {}
                }
            }
            Ok(())
        }

        fn namespace_busy(&self, namespace: &Path) -> bool {
            let st = self.st();
            st.procs
                .iter()
                .any(|(pid, p)| p.alive && namespace == Path::new(&format!("pid:[{pid}]")))
        }

        fn sample_guests(&self, targets: &[GuestTarget]) -> HashMap<PathBuf, GuestSample> {
            std::thread::sleep(self.sample_delay);
            let mut st = self.st();
            st.pss_scans += 1;
            let mut out = HashMap::new();
            for (pid, proc_) in &st.procs {
                let ns = PathBuf::from(format!("pid:[{pid}]"));
                if !proc_.alive || st.unscannable.contains(&proc_.instance) {
                    continue;
                }
                let Some(target) = targets.iter().find(|t| t.namespace == ns) else {
                    continue;
                };
                assert_eq!(target.cgroup, InstanceCgroup::proc_path(&proc_.instance));
                let mut sample = Self::guest_sample(&st, &proc_.instance);
                sample.pss_kb = st.pss_kb.get(&proc_.instance).copied().unwrap_or(0);
                sample.pss_sampled = 1;
                sample.cpu_usec = 9_000;
                sample.cpu_sampled = sample.processes();
                out.insert(ns, sample);
            }
            out
        }

        fn scan_membership(&self, instance_id: &str, namespace: &Path) -> GuestSample {
            let mut st = self.st();
            st.membership_scans += 1;
            let found = st.procs.iter().any(|(pid, p)| {
                p.alive
                    && p.instance == instance_id
                    && namespace == Path::new(&format!("pid:[{pid}]"))
            });
            let mut sample = if found {
                Self::guest_sample(&st, instance_id)
            } else {
                GuestSample::default()
            };
            sample.foreign_in_cgroup = Some(u32::from(st.foreign.contains(instance_id)));
            sample
        }

        fn read_limits(&self, instance_id: &str) -> LimitFiles {
            let st = self.st();
            st.limit_files.get(instance_id).cloned().unwrap_or_else(|| {
                st.limits
                    .get(instance_id)
                    .map(LimitFiles::expected)
                    .unwrap_or_default()
            })
        }

        fn memory_current_bytes(&self, _instance_id: &str) -> Option<u64> {
            Some(777)
        }

        fn cpu_usage_usec(&self, _instance_id: &str) -> u64 {
            5
        }

        fn overload_sample(&self, instance_id: &str, namespace: &Path) -> Result<Sample> {
            std::thread::sleep(self.overload_delay);
            let mut st = self.st();
            let own = st.procs.iter().any(|(pid, p)| {
                p.instance == instance_id && namespace == Path::new(&format!("pid:[{pid}]"))
            });
            assert!(own, "sampled a namespace of another guest");
            *st.overload_reads
                .entry(instance_id.to_string())
                .or_default() += 1;
            if st.overload_fail.contains(instance_id) {
                bail!("simulated counter failure");
            }
            Ok(st.overload.get(instance_id).cloned().unwrap_or_default())
        }

        fn overload_judge(&self) -> Box<dyn OverloadJudge> {
            self.st().judges += 1;
            if self.real_detector {
                Box::new(Detector::default())
            } else {
                Box::new(ScriptedJudge::default())
            }
        }

        fn leftover_evidence(
            &self,
            instance_id: &str,
            instance_runtime_dir: &Path,
            init: Option<ProcIdentity>,
        ) -> Evidence {
            let st = self.st();
            let alive = |p: &ProcIdentity| {
                st.procs
                    .get(&p.pid)
                    .is_some_and(|f| f.alive && f.start_ticks == p.start_ticks)
            };
            let populated = st
                .procs
                .values()
                .any(|p| p.alive && p.instance == instance_id);
            let mut mounts: Vec<PathBuf> = st
                .mounts
                .iter()
                .filter(|m| m.starts_with(instance_runtime_dir))
                .cloned()
                .collect();
            mounts.sort();
            Evidence {
                init: init.filter(|p| alive(p)).map(|p| p.pid),
                cgroup: (st.cgroups.contains(instance_id) && populated).then(|| {
                    recovery::CgroupEvidence {
                        path: PathBuf::from(format!("/fake/cgroup/ferrodroid/{instance_id}")),
                    }
                }),
                mounts,
                unknown: if st.unreadable.contains(instance_id) {
                    vec!["its mounts cannot be checked".into()]
                } else {
                    Vec::new()
                },
            }
        }
    }

    // -----------------------------------------------------------------------------------------
    // Fixtures
    // -----------------------------------------------------------------------------------------

    struct Fixture {
        backend: Arc<LinuxContainerBackend>,
        host: Arc<FakeHost>,
        root: PathBuf,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn fast_timing() -> Timing {
        Timing {
            stop_grace: Duration::from_millis(100),
            kill_confirm: Duration::from_millis(150),
            freeze_confirm: Duration::from_millis(100),
            poll: Duration::from_millis(5),
            exit_monitor: Duration::from_millis(10),
            spawn_timeout: Duration::from_secs(1),
            overload_monitor: Duration::from_millis(10),
            overload_grace: Duration::from_millis(150),
        }
    }

    fn fixture_with(tag: &str, host: FakeHost) -> Fixture {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "ferrodroid-lifecycle-{tag}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        let paths = FerroPaths::from_root(root.join("data"), root.join("run"));
        paths.ensure_base_dirs().unwrap();
        let host = Arc::new(host);
        let backend = LinuxContainerBackend::with_host(
            paths,
            Arc::clone(&host) as Arc<dyn ContainerHost>,
            fast_timing(),
        );
        Fixture {
            backend: Arc::new(backend),
            host,
            root,
        }
    }

    fn fixture(tag: &str) -> Fixture {
        fixture_with(tag, FakeHost::default())
    }

    impl Fixture {
        fn install_template(&self) -> PathBuf {
            let dir = self.root.join("data/templates/tpl");
            std::fs::create_dir_all(dir.join("data-base")).unwrap();
            // The on-disk manifest path is deliberately stale. Only the store layout is authoritative.
            std::fs::write(
                dir.join("template.toml"),
                r#"
                name = "tpl"
                description = "temporary test template"
                source_instance = "master"
                base_image = "test-image"
                sanitized_identity = true
                data_base = "/unused/old/location"
            "#,
            )
            .unwrap();
            dir
        }

        /// Simulates a daemon restart: the old daemon run ends, a new one starts on the same
        /// host state and directories with an empty registry.
        fn restart(&mut self) {
            let paths = FerroPaths::from_root(self.root.join("data"), self.root.join("run"));
            self.backend = Arc::new(LinuxContainerBackend::with_host(
                paths,
                Arc::clone(&self.host) as Arc<dyn ContainerHost>,
                fast_timing(),
            ));
        }

        fn record_path(&self, id: &str) -> PathBuf {
            self.root.join("run/lifecycle").join(format!("{id}.json"))
        }

        fn records(&self) -> RecordStore {
            RecordStore::new(&self.root.join("run"))
        }

        /// Creates the record directory as the daemon would: private to its user.
        fn private_record_dir(&self) {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(self.root.join("run/lifecycle"))
                .unwrap();
        }

        /// Plants a record file with exactly these bytes.
        fn plant_record(&self, id: &str, raw: &[u8]) {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            self.private_record_dir();
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(self.record_path(id))
                .unwrap()
                .write_all(raw)
                .unwrap();
        }
    }

    /// Stands in for log output whose loss used to panic (tracing reports a failed write
    /// with `eprintln!`, which panics once stderr is closed too).
    struct PanickingLogWriter;

    impl io::Write for PanickingLogWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            panic!("log output is gone");
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn panicking_logs() -> tracing::subscriber::DefaultGuard {
        tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(|| PanickingLogWriter)
                .finish(),
        )
    }

    /// Refusals carry brief, safe advice: no commands, paths or forced cleanup.
    fn assert_safe_advice(result: Result<impl std::fmt::Debug>, action: &str) -> String {
        let text = err_text(result.unwrap_err());
        for expected in [
            action,
            "reboot the computer",
            "keep the instance data as it is",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in {text}");
        }
        for forbidden in ["sudo", "kill", "umount", "/run/", "/sys/", "/tmp/"] {
            assert!(!text.contains(forbidden), "unsafe {forbidden:?} in {text}");
        }
        text
    }

    fn assert_leftover_error(result: Result<impl std::fmt::Debug>, action: &str) -> String {
        let text = assert_safe_advice(result, action);
        assert!(text.contains("earlier ferrodroidd run"), "{text}");
        text
    }

    fn config(id: &str, slot: u16) -> InstanceConfig {
        let mut cfg = InstanceConfig::new(id, "test-image", slot, DevicePreset::default());
        cfg.id = id.to_string();
        cfg.enable_arm_translation = false;
        cfg
    }

    async fn wait_for(mut cond: impl FnMut() -> bool) -> bool {
        for _ in 0..400 {
            if cond() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        cond()
    }

    fn err_text(err: anyhow::Error) -> String {
        format!("{err:#}")
    }

    // -----------------------------------------------------------------------------------------
    // Lifecycle
    // -----------------------------------------------------------------------------------------

    #[test]
    fn audio_clock_does_not_depend_on_wayland() {
        let mut cfg = config("silent", 1);
        for display in [None, Some("/tmp/wayland-0")] {
            let silent = props::build_android_props(&cfg, display, false, false);
            assert_eq!(silent["ro.hardware.audio"], "default");
            assert_eq!(silent["ro.hardware.audio.primary"], "default");
        }
        let host = props::build_android_props(&cfg, Some("/tmp/wayland-0"), true, false);
        assert_eq!(host["ro.hardware.audio.primary"], "waydroid");
        cfg.extra_props
            .insert("ro.hardware.audio".into(), "custom".into());
        assert_eq!(
            props::build_android_props(&cfg, None, false, false)["ro.hardware.audio.primary"],
            "custom"
        );
        cfg.extra_props
            .insert("ro.hardware.audio.primary".into(), "specific".into());
        assert_eq!(
            props::build_android_props(&cfg, None, false, false)["ro.hardware.audio.primary"],
            "specific"
        );
    }

    #[test]
    fn desktop_mounts_keep_verified_sockets_when_names_change() {
        use std::os::unix::net::UnixListener;
        let dir = crate::socket::tests::TestDir::new("desktop");
        let path = dir.0.join("wayland-0");
        let _display = UnixListener::bind(&path).unwrap();
        let original = std::fs::metadata(&path).unwrap().ino();
        let uid = nix::unistd::geteuid().as_raw();
        let pulse_dir = dir.0.join("pulse");
        std::fs::create_dir(&pulse_dir).unwrap();
        std::fs::write(pulse_dir.join("native"), b"not a socket").unwrap();
        let desktop = DesktopSockets::open(path.to_str().unwrap(), uid).unwrap();
        assert!(desktop.pulse.is_none());
        DesktopSockets::reopen_for_mount(&path, &desktop.wayland).unwrap();
        std::fs::remove_file(&path).unwrap();
        let _other = UnixListener::bind(&path).unwrap();
        assert!(DesktopSockets::reopen_for_mount(&path, &desktop.wayland).is_err());
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, b"replacement").unwrap();
        let pinned = std::fs::metadata(DesktopSockets::fd_path(&desktop.wayland)).unwrap();
        assert_eq!(pinned.ino(), original);
        assert!(pinned.file_type().is_socket());
        assert!(DesktopSockets::socket_file(&path, Some(uid)).is_err());
    }

    #[tokio::test]
    async fn direct_boot_recovers_an_interrupted_template_swap() {
        let fx = fixture("recover-template");
        let dir = fx.install_template();
        let backup = dir.with_file_name(".tpl.old-interrupted");
        std::fs::rename(&dir, &backup).unwrap();
        let mut cfg = config("guest", 4);
        cfg.data_template = Some("tpl".into());
        fx.backend.start(&cfg, None).await.unwrap();
        assert!(dir.join("data-base").is_dir());
        assert!(!backup.exists());
        fx.backend.stop("guest", false).await.unwrap();
        fx.host.assert_baseline();
    }

    #[tokio::test]
    async fn direct_boot_refuses_ambiguous_template_and_releases_slot() {
        let fx = fixture("ambiguous-template");
        let dir = fx.root.join("data/templates/tpl");
        for suffix in ["first", "second"] {
            fx.install_template();
            std::fs::rename(&dir, dir.with_file_name(format!(".tpl.old-{suffix}"))).unwrap();
        }
        let mut cfg = config("guest", 4);
        cfg.data_template = Some("tpl".into());
        let error = fx.backend.start(&cfg, None).await.unwrap_err();
        assert!(format!("{error:#}").contains("cannot prepare template"));
        assert!(!dir.exists());
        assert!(!fx.record_path("guest").exists());
        fx.host.assert_baseline();
        fx.backend.start(&config("other", 4), None).await.unwrap();
        fx.backend.stop("other", false).await.unwrap();
        fx.host.assert_baseline();
    }

    #[tokio::test]
    async fn low_memory_blocks_before_mounts_and_does_not_prevent_stop() {
        let fx = fixture("admission");
        let first = config("alpha", 3);
        let second = config("beta", 4);
        fx.host.st().available_mib = Some(4095);
        let err = fx.backend.start(&first, None).await.unwrap_err();
        assert!(err.to_string().contains("Low host memory"));
        assert_eq!(fx.host.st().spawns, 0);
        fx.host.assert_baseline();
        fx.host.st().available_mib = Some(4096);
        fx.backend.start(&first, None).await.unwrap();
        let err = fx.backend.start(&second, None).await.unwrap_err();
        assert!(err.to_string().contains("2048 MiB for recent launches"));
        assert_eq!(fx.host.st().spawns, 1);
        fx.host.st().available_mib = Some(0);
        fx.backend.stop("alpha", false).await.unwrap();
        fx.host.assert_baseline();
        fx.host.st().available_mib = Some(4096);
        fx.backend.start(&second, None).await.unwrap();
        fx.backend.stop("beta", false).await.unwrap();
        fx.host.assert_baseline();
    }

    #[tokio::test]
    async fn start_then_stop_returns_host_to_baseline() {
        let fx = fixture("basic");
        fx.install_template();
        let mut cfg = config("alpha", 3);
        cfg.data_template = Some("tpl".into());
        let dir = crate::socket::tests::TestDir::new("display");
        let path = dir.0.join("wl-0");
        let _listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let status = fx.backend.start(&cfg, path.to_str()).await.unwrap();
        assert_eq!(status.state, InstanceState::Running);
        assert_eq!(status.ip_address, "10.177.0.5");
        assert!(status.metrics.pid.is_some());
        {
            let st = fx.host.st();
            assert_eq!(st.mounts.len(), 3, "data, rootfs and binderfs mounted");
            assert!(st.cgroups.contains("alpha"));
            assert!(st.networks.contains(&3));
        }
        assert!(fx.root.join("run/instances/alpha/waydroid.prop").exists());

        fx.backend.stop("alpha", false).await.unwrap();
        fx.host.assert_baseline();
        assert!(!fx.root.join("run/instances/alpha/waydroid.prop").exists());
        assert!(fx.backend.list_statuses().await.unwrap().is_empty());
        assert!(fx.backend.status("alpha").await.is_err());
        assert!(fx.backend.stop("alpha", false).await.is_err());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_starts_of_same_id_spawn_once() {
        let fx = fixture_with(
            "same-id",
            FakeHost {
                spawn_delay: Duration::from_millis(60),
                ..FakeHost::default()
            },
        );
        let cfg = config("dup", 4);
        let tasks: Vec<_> = (0..4)
            .map(|_| {
                let backend = Arc::clone(&fx.backend);
                let cfg = cfg.clone();
                tokio::spawn(async move { backend.start(&cfg, None).await })
            })
            .collect();
        let mut ok = 0;
        for task in tasks {
            match task.await.unwrap() {
                Ok(_) => ok += 1,
                Err(err) => assert!(
                    err_text(err).contains("already running"),
                    "unexpected error"
                ),
            }
        }
        assert_eq!(ok, 1);
        {
            let st = fx.host.st();
            assert_eq!(st.spawns, 1);
            assert!(!st.overlapping_spawn);
        }
        fx.backend.stop("dup", true).await.unwrap();
        fx.host.assert_baseline();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn network_slots_are_reserved_exclusively() {
        let fx = fixture_with(
            "slots",
            FakeHost {
                spawn_delay: Duration::from_millis(40),
                ..FakeHost::default()
            },
        );
        let tasks: Vec<_> = ["s1", "s2", "s3"]
            .into_iter()
            .map(|id| {
                let backend = Arc::clone(&fx.backend);
                tokio::spawn(async move { backend.start(&config(id, 7), None).await })
            })
            .collect();
        let mut ok = 0;
        for task in tasks {
            match task.await.unwrap() {
                Ok(_) => ok += 1,
                Err(err) => assert!(err_text(err).contains("network slot 7")),
            }
        }
        assert_eq!(ok, 1);

        let owner = fx.backend.list_statuses().await.unwrap().remove(0).id;
        let blocked = fx
            .backend
            .start(&config("late", 7), None)
            .await
            .unwrap_err();
        assert!(err_text(blocked).contains(&format!("reserved by instance `{owner}`")));

        fx.backend.stop(&owner, false).await.unwrap();
        fx.backend.start(&config("late", 7), None).await.unwrap();
        fx.backend.stop("late", false).await.unwrap();
        fx.host.assert_baseline();
    }

    #[tokio::test]
    async fn failed_boot_rolls_back_every_stage() {
        for step in [
            "orphan", "image", "data", "rootfs", "binderfs", "cgroup", "spawn",
        ] {
            let fx = fixture("rollback");
            fx.install_template();
            fx.host.fail(step);
            let mut cfg = config("boot", 9);
            cfg.data_template = Some("tpl".into());
            let err = fx.backend.start(&cfg, None).await.unwrap_err();
            assert!(
                err_text(err).contains("all acquired resources were released"),
                "step {step}"
            );
            fx.host.assert_baseline();
            assert!(
                fx.backend.list_statuses().await.unwrap().is_empty(),
                "step {step}"
            );

            fx.host.heal();
            fx.backend.start(&cfg, None).await.unwrap();
            fx.backend.stop("boot", true).await.unwrap();
            fx.host.assert_baseline();
        }
    }

    #[tokio::test]
    async fn init_exiting_during_boot_rolls_back() {
        let fx = fixture("early-exit");
        fx.host.st().exit_on_start = true;
        let err = fx
            .backend
            .start(&config("early", 2), None)
            .await
            .unwrap_err();
        assert!(err_text(err).contains("exited during startup"));
        fx.host.assert_baseline();
        assert!(fx.backend.list_statuses().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn network_failure_keeps_instance_headless_and_cleans_up() {
        let fx = fixture("headless");
        fx.host.fail("network");
        let status = fx
            .backend
            .start(&config("headless", 5), None)
            .await
            .unwrap();
        assert_eq!(status.state, InstanceState::Running);
        fx.host.heal();
        fx.backend.stop("headless", false).await.unwrap();
        fx.host.assert_baseline();
    }

    #[tokio::test]
    async fn incomplete_rollback_keeps_slot_until_stop_succeeds() {
        let fx = fixture("sticky");
        fx.host.fail("spawn");
        fx.host.fail("unmount_rootfs");
        let err = fx
            .backend
            .start(&config("sticky", 11), None)
            .await
            .unwrap_err();
        assert!(err_text(err).contains("rollback incomplete"));

        let status = fx.backend.status("sticky").await.unwrap();
        assert_eq!(status.state, InstanceState::Failed);
        let blocked = fx
            .backend
            .start(&config("other", 11), None)
            .await
            .unwrap_err();
        assert!(err_text(blocked).contains("already reserved"));
        let again = fx
            .backend
            .start(&config("sticky", 11), None)
            .await
            .unwrap_err();
        assert!(err_text(again).contains("run stop to retry"));
        {
            let st = fx.host.st();
            assert_eq!(st.mounts.len(), 1, "only the rootfs stays mounted");
            assert!(st.cgroups.is_empty() && st.networks.is_empty());
        }

        fx.host.heal();
        fx.backend.stop("sticky", false).await.unwrap();
        fx.host.assert_baseline();
        fx.backend.start(&config("other", 11), None).await.unwrap();
        fx.backend.stop("other", false).await.unwrap();
    }

    #[tokio::test]
    async fn graceful_stop_escalates_to_sigkill() {
        let fx = fixture("escalate");
        fx.host.st().ignore_term = true;
        fx.backend
            .start(&config("stubborn", 6), None)
            .await
            .unwrap();
        fx.backend.stop("stubborn", false).await.unwrap();
        let signals: Vec<Signal> = fx.host.st().signals.iter().map(|(_, s)| *s).collect();
        assert_eq!(signals, vec![Signal::SIGTERM, Signal::SIGKILL]);
        fx.host.assert_baseline();
    }

    #[tokio::test]
    async fn forced_stop_skips_sigterm_and_keeps_storm_frozen() {
        let fx = fixture("force");
        fx.backend.start(&config("cold", 8), None).await.unwrap();
        fx.backend.freeze("cold").await.unwrap();
        fx.backend.stop("cold", true).await.unwrap();
        assert_eq!(fx.host.st().thaw_requests, 0);
        let signals: Vec<Signal> = fx.host.st().signals.iter().map(|(_, s)| *s).collect();
        assert_eq!(signals, vec![Signal::SIGKILL]);
        fx.host.assert_baseline();
    }

    #[tokio::test]
    async fn unconfirmed_stop_keeps_ownership_until_retry() {
        let fx = fixture("unkillable");
        {
            let mut st = fx.host.st();
            st.ignore_term = true;
            st.ignore_kill = true;
        }
        fx.backend.start(&config("zombie", 12), None).await.unwrap();
        let err = fx.backend.stop("zombie", false).await.unwrap_err();
        assert!(err_text(err).contains("still alive"));

        let status = fx.backend.status("zombie").await.unwrap();
        assert_eq!(status.state, InstanceState::Failed);
        {
            let st = fx.host.st();
            assert_eq!(
                st.mounts.len(),
                2,
                "mounts kept while the process may still use them"
            );
            assert!(st.cgroups.contains("zombie"));
            assert!(st.networks.contains(&12));
        }
        let blocked = fx
            .backend
            .start(&config("next", 12), None)
            .await
            .unwrap_err();
        assert!(err_text(blocked).contains("already reserved"));

        fx.host.kill_instance("zombie");
        fx.backend.stop("zombie", true).await.unwrap();
        fx.host.assert_baseline();
    }

    #[tokio::test]
    async fn unexpected_exit_is_detected_and_reclaimed() {
        let fx = fixture("crash");
        fx.backend.start(&config("crashy", 13), None).await.unwrap();
        fx.host.kill_instance("crashy");
        let backend = Arc::clone(&fx.backend);
        assert!(
            wait_for(|| lock(&backend.inner.registry).is_empty()).await,
            "exit monitor did not reclaim the instance"
        );
        fx.host.assert_baseline();
        // The slot is free again.
        fx.backend.start(&config("crashy", 13), None).await.unwrap();
        fx.backend.stop("crashy", false).await.unwrap();
    }

    #[tokio::test]
    async fn failed_exit_cleanup_stays_visible_and_recoverable() {
        let fx = fixture("crash-sticky");
        fx.backend.start(&config("crashy", 14), None).await.unwrap();
        fx.host.fail("remove_cgroup");
        fx.host.kill_instance("crashy");
        let backend = Arc::clone(&fx.backend);
        assert!(
            wait_for(|| {
                lock(&backend.inner.registry)
                    .get("crashy")
                    .is_some_and(|e| e.phase == Phase::Failed)
            })
            .await
        );
        assert_eq!(
            fx.backend.status("crashy").await.unwrap().state,
            InstanceState::Failed
        );
        fx.host.heal();
        fx.backend.stop("crashy", false).await.unwrap();
        fx.host.assert_baseline();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn racing_start_and_stop_stay_consistent() {
        let fx = fixture_with(
            "race",
            FakeHost {
                spawn_delay: Duration::from_millis(20),
                ..FakeHost::default()
            },
        );
        for round in 0..10 {
            let cfg = config("racer", 15);
            let a = {
                let backend = Arc::clone(&fx.backend);
                tokio::spawn(async move { backend.start(&cfg, None).await.map(|_| ()) })
            };
            let b = {
                let backend = Arc::clone(&fx.backend);
                tokio::spawn(async move { backend.stop("racer", round % 2 == 0).await })
            };
            let _ = a.await.unwrap();
            let _ = b.await.unwrap();

            let registered = lock(&fx.backend.inner.registry).contains_key("racer");
            assert_eq!(registered, fx.host.alive_count() == 1, "round {round}");
            if registered {
                fx.backend.stop("racer", true).await.unwrap();
            }
            fx.host.assert_baseline();
            assert!(!fx.host.st().overlapping_spawn);
        }
        assert!(lock(&fx.backend.inner.op_locks).is_empty(), "op locks leak");
    }

    #[tokio::test]
    async fn freeze_and_thaw_are_confirmed() {
        let fx = fixture("freeze");
        fx.backend.start(&config("ice", 16), None).await.unwrap();
        fx.backend.freeze("ice").await.unwrap();
        assert_eq!(
            fx.backend.status("ice").await.unwrap().state,
            InstanceState::Frozen
        );
        fx.backend.thaw("ice").await.unwrap();
        assert_eq!(
            fx.backend.status("ice").await.unwrap().state,
            InstanceState::Running
        );
        assert!(fx.backend.freeze("missing").await.is_err());

        fx.host.fail("freeze");
        assert!(fx.backend.freeze("ice").await.is_err());
        fx.host.heal();

        fx.host.kill_instance("ice");
        let err = fx.backend.freeze("ice").await.unwrap_err();
        assert!(err_text(err).contains("not running"));
        let backend = Arc::clone(&fx.backend);
        assert!(wait_for(|| lock(&backend.inner.registry).is_empty()).await);
        fx.host.assert_baseline();
    }

    #[tokio::test]
    async fn status_reports_cgroup_coverage_for_each_guest_in_one_scan() {
        let fx = fixture("coverage");
        for (id, slot) in [("full", 50), ("leaky", 51), ("blind", 52)] {
            fx.backend.start(&config(id, slot), None).await.unwrap();
        }
        fx.host
            .add_member("full", Some("/ferrodroid/full/uid_1000/pid_3"));
        fx.host.add_member("leaky", Some("/uid_10057/pid_12"));
        fx.host.add_member("leaky", Some("/uid_10057/pid_12"));
        // A process in another guest's cgroup is not covered by its own.
        fx.host.add_member("leaky", Some("/ferrodroid/full"));
        fx.host.add_member("leaky", None);
        {
            let mut st = fx.host.st();
            st.pss_kb.insert("full".into(), 100);
            st.pss_kb.insert("leaky".into(), 200);
            st.unscannable.insert("blind".into());
            st.limit_files.insert(
                "leaky".into(),
                LimitFiles {
                    cpu_max: Some("max 100000\n".into()),
                    ..LimitFiles::expected(&ResourceLimits::default())
                },
            );
            st.pss_scans = 0;
        }
        let list = fx.backend.list_statuses().await.unwrap();
        assert_eq!(fx.host.st().pss_scans, 1, "one scan covers every guest");
        let status_of = |id: &str| list.iter().find(|s| s.id == id).unwrap().clone();
        let report_of = |id: &str| status_of(id).metrics.coverage.unwrap();

        let full = report_of("full");
        assert_eq!((full.guest_processes, full.in_instance_cgroup), (2, 2));
        assert!(full.cgroup_complete && full.memory_complete);
        assert_eq!(full.memory_source, MemorySource::GuestPss);
        assert_eq!(status_of("full").metrics.memory_current_bytes, 100 * 1024);
        assert_eq!(full.guest_cpu_usec, Some(9_000));
        let limits = full.limits.clone().unwrap();
        assert_eq!(limits.pids_max, Some(coverage::GUEST_TASK_LIMIT));
        assert_eq!(limits.cpu_quota_percent, Some(200));
        assert!(full.warnings.is_empty(), "{:?}", full.warnings);

        let leaky = report_of("leaky");
        assert_eq!(
            (
                leaky.guest_processes,
                leaky.in_instance_cgroup,
                leaky.outside_instance_cgroup,
                leaky.unreadable_processes
            ),
            (5, 1, 3, 1)
        );
        assert!(!leaky.cgroup_complete);
        assert!(
            !leaky.memory_complete,
            "an unreadable process may hold memory"
        );
        assert_eq!(
            leaky.outside_cgroups,
            vec![
                "/uid_10057/pid_12".to_string(),
                "/ferrodroid/full".to_string()
            ]
        );
        assert_eq!(leaky.limits.as_ref().unwrap().cpu_quota_percent, None);
        let text = leaky.warnings.join("\n");
        assert!(
            text.contains("3 of 5 guest processes run outside"),
            "{text}"
        );
        assert!(text.contains("could not be read"), "{text}");
        assert!(text.contains("Limit: cpu.max allows unlimited"), "{text}");

        let blind = report_of("blind");
        assert_eq!(blind.guest_processes, 0);
        assert!(!blind.cgroup_complete && !blind.memory_complete);
        assert_eq!(blind.memory_source, MemorySource::InstanceCgroup);
        assert_eq!(status_of("blind").metrics.memory_current_bytes, 777);
        assert!(
            blind.warnings[0].contains("could not be scanned"),
            "{:?}",
            blind.warnings
        );

        for id in ["full", "leaky", "blind"] {
            fx.backend.stop(id, true).await.unwrap();
        }
        fx.host.assert_baseline();
    }

    #[tokio::test]
    async fn freeze_is_refused_unless_exactly_the_guest_is_covered() {
        let fx = fixture("freeze-partial");
        fx.backend.start(&config("split", 53), None).await.unwrap();
        fx.host.add_member("split", Some("/uid_1047/pid_9"));
        let err = err_text(fx.backend.freeze("split").await.unwrap_err());
        assert!(
            err.contains(
                "1 of 2 guest processes run outside the instance cgroup (in /uid_1047/pid_9)"
            ),
            "{err}"
        );
        assert!(err.contains("Nothing was changed"), "{err}");
        assert!(fx.host.st().frozen.is_empty());
        let status = fx.backend.status("split").await.unwrap();
        assert_eq!(status.state, InstanceState::Running);
        assert!(!status.metrics.coverage.unwrap().partially_frozen);

        fx.host.st().members.clear();
        fx.host.add_member("split", None);
        let err = err_text(fx.backend.freeze("split").await.unwrap_err());
        assert!(err.contains("could not be read"), "{err}");
        assert!(fx.host.st().frozen.is_empty());

        // Host processes inside the instance cgroup would be frozen with the guest.
        fx.host.st().members.clear();
        fx.host.st().foreign.insert("split".into());
        let err = err_text(fx.backend.freeze("split").await.unwrap_err());
        assert!(err.contains("do not belong to the guest"), "{err}");
        assert!(fx.host.st().frozen.is_empty());

        fx.host.st().foreign.clear();
        fx.host
            .add_member("split", Some("/ferrodroid/split/uid_0/pid_4"));
        fx.backend.freeze("split").await.unwrap();
        fx.backend.thaw("split").await.unwrap();
        fx.backend.stop("split", true).await.unwrap();
        fx.host.assert_baseline();
    }

    #[tokio::test]
    async fn broken_or_unconfirmed_freeze_is_withdrawn() {
        let fx = fixture("freeze-rollback");
        fx.backend
            .start(&config("slippery", 54), None)
            .await
            .unwrap();
        fx.host
            .st()
            .escape_on_freeze
            .insert("slippery".into(), "/uid_1047/pid_77".into());
        let err = err_text(fx.backend.freeze("slippery").await.unwrap_err());
        assert!(
            err.contains("after freezing, 1 of 2 guest processes run outside"),
            "{err}"
        );
        assert!(err.contains("The freeze was withdrawn"), "{err}");
        assert!(fx.host.st().frozen.is_empty());
        assert_eq!(
            fx.backend.status("slippery").await.unwrap().state,
            InstanceState::Running
        );

        fx.host.st().members.clear();
        fx.host.st().freeze_stuck.insert("slippery".into());
        let err = err_text(fx.backend.freeze("slippery").await.unwrap_err());
        assert!(err.contains("was not confirmed"), "{err}");
        assert!(err.contains("withdrawn"), "{err}");
        assert!(fx.host.st().frozen.is_empty());

        fx.host.st().freeze_stuck.clear();
        fx.host.fail("freeze");
        let err = err_text(fx.backend.freeze("slippery").await.unwrap_err());
        assert!(err.contains("simulated freeze failure"), "{err}");
        assert!(fx.host.st().frozen.is_empty());
        fx.host.heal();
        fx.backend.stop("slippery", true).await.unwrap();
        fx.host.assert_baseline();
    }

    #[tokio::test]
    async fn failed_withdrawal_is_reported_and_thaw_recovers_the_guest() {
        let fx = fixture("freeze-half");
        fx.backend.start(&config("half", 55), None).await.unwrap();
        fx.backend.start(&config("other", 57), None).await.unwrap();
        fx.host
            .st()
            .escape_on_freeze
            .insert("half".into(), "/uid_1047/pid_78".into());
        fx.host.fail("thaw");
        let err = err_text(fx.backend.freeze("half").await.unwrap_err());
        assert!(err.contains("may be partially frozen"), "{err}");
        assert!(err.contains("Run thaw"), "{err}");

        let status = fx.backend.status("half").await.unwrap();
        assert_eq!(status.state, InstanceState::Frozen, "thaw stays offered");
        let report = status.metrics.coverage.unwrap();
        assert!(report.partially_frozen);
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("outside it keep running")),
            "{:?}",
            report.warnings
        );
        // The other guest is untouched.
        let other = fx.backend.status("other").await.unwrap();
        assert_eq!(other.state, InstanceState::Running);
        assert!(other.metrics.coverage.unwrap().cgroup_complete);

        fx.host.heal();
        // Thawing does not depend on coverage, which is still partial.
        fx.backend.thaw("half").await.unwrap();
        let status = fx.backend.status("half").await.unwrap();
        assert_eq!(status.state, InstanceState::Running);
        assert!(!status.metrics.coverage.unwrap().partially_frozen);
        for id in ["half", "other"] {
            fx.backend.stop(id, true).await.unwrap();
        }
        fx.host.assert_baseline();
    }

    // -----------------------------------------------------------------------------------------
    // Overload protection
    // -----------------------------------------------------------------------------------------

    impl Fixture {
        fn load(&self, id: &str, tasks: u64) {
            let sample = Sample {
                tasks,
                ..Sample::default()
            };
            self.host.st().overload.insert(id.to_string(), sample);
        }

        fn protection(&self, id: &str) -> Option<ProtectionState> {
            lock(&self.backend.inner.registry)
                .get(id)
                .and_then(|entry| entry.protection.state())
        }

        fn overload_reads(&self, id: &str) -> usize {
            self.host.st().overload_reads.get(id).copied().unwrap_or(0)
        }

        async fn protection_status(&self, id: &str) -> (InstanceState, Option<ProtectionStatus>) {
            let status = self.backend.status(id).await.unwrap();
            (status.state, status.metrics.protection.map(|p| *p))
        }

        async fn protection_message(&self, id: &str) -> String {
            self.protection_status(id).await.1.unwrap().message
        }
    }

    async fn ticks(n: u32) {
        tokio::time::sleep(fast_timing().overload_monitor * n).await;
    }

    #[tokio::test]
    async fn overload_pauses_only_that_guest_and_resume_clears_it() {
        let fx = fixture("overload-pause");
        fx.backend.start(&config("storm", 60), None).await.unwrap();
        fx.backend.start(&config("calm", 61), None).await.unwrap();
        fx.load("calm", 1500);
        fx.load("storm", 9000);
        assert!(wait_for(|| fx.protection("storm") == Some(ProtectionState::Paused)).await);

        let (state, protection) = fx.protection_status("storm").await;
        assert_eq!(state, InstanceState::Frozen);
        let message = protection.unwrap().message;
        for expected in [
            "Paused automatically: 9000 tasks near the limit",
            "Nothing was stopped or deleted",
            "resume (thaw)",
        ] {
            assert!(message.contains(expected), "{message}");
        }
        assert_eq!(
            fx.protection_status("calm").await,
            (InstanceState::Running, None)
        );
        {
            let st = fx.host.st();
            assert!(st.signals.is_empty(), "nothing is signalled");
            assert_eq!(st.frozen, HashSet::from(["storm".to_string()]));
            assert_eq!(st.membership_scans, 2, "checked before and after freezing");
        }
        assert_eq!(fx.host.alive_count(), 2);

        // The pause holds while the load persists: no sampling and no automatic resume.
        let reads = fx.overload_reads("storm");
        ticks(6).await;
        assert_eq!(fx.overload_reads("storm"), reads);
        assert!(fx.host.st().frozen.contains("storm"));

        // A resume clears the decision and restarts observation after a grace.
        let judges = fx.host.st().judges;
        let resumed = Instant::now();
        fx.backend.thaw("storm").await.unwrap();
        assert_eq!(
            fx.protection_status("storm").await,
            (InstanceState::Running, None)
        );
        ticks(2).await;
        if resumed.elapsed() < fast_timing().overload_grace {
            assert_eq!(
                fx.protection("storm"),
                None,
                "paused again within the grace"
            );
        }
        assert!(wait_for(|| fx.protection("storm") == Some(ProtectionState::Paused)).await);
        assert!(
            fx.host.st().judges > judges,
            "observations restart after a resume"
        );

        // Stop works on an automatically paused guest and ends its monitor.
        fx.backend.stop("storm", false).await.unwrap();
        fx.backend.stop("calm", false).await.unwrap();
        fx.host.assert_baseline();
        let reads = fx.overload_reads("storm");
        ticks(6).await;
        assert_eq!(
            fx.overload_reads("storm"),
            reads,
            "monitor ends with its guest"
        );
        assert!(lock(&fx.backend.inner.op_locks).is_empty());
    }

    #[tokio::test]
    async fn overload_warning_needs_no_scans_and_clears_when_healthy() {
        let fx = fixture("overload-warn");
        fx.backend.start(&config("warm", 62), None).await.unwrap();
        let scans = |fx: &Fixture| {
            let st = fx.host.st();
            (st.membership_scans, st.pss_scans)
        };
        let before = scans(&fx);
        fx.load("warm", 5000);
        assert!(wait_for(|| fx.protection("warm") == Some(ProtectionState::Warning)).await);
        assert_eq!(
            scans(&fx),
            before,
            "routine monitoring needs no broad scans"
        );
        assert!(fx.host.st().frozen.is_empty());

        let (state, protection) = fx.protection_status("warm").await;
        assert_eq!(state, InstanceState::Running);
        let message = protection.unwrap().message;
        assert!(
            message.contains("5000 tasks") && message.contains("keeps running"),
            "{message}"
        );
        fx.load("warm", 1500);
        assert!(wait_for(|| fx.protection("warm").is_none()).await);
        fx.backend.stop("warm", false).await.unwrap();
        fx.host.assert_baseline();
    }

    #[tokio::test]
    async fn manual_pause_is_never_taken_over_or_resumed() {
        let fx = fixture("overload-manual");
        fx.backend.start(&config("held", 63), None).await.unwrap();
        fx.load("held", 5000);
        assert!(wait_for(|| fx.protection("held") == Some(ProtectionState::Warning)).await);
        fx.backend.freeze("held").await.unwrap();
        fx.load("held", 9000);
        ticks(2).await;
        let reads = fx.overload_reads("held");
        ticks(6).await;
        assert_eq!(
            fx.overload_reads("held"),
            reads,
            "a paused guest is not sampled"
        );
        assert_eq!(
            fx.protection("held"),
            None,
            "the manual pause replaces the warning"
        );
        {
            let st = fx.host.st();
            assert_eq!(st.membership_scans, 2, "only the manual freeze checked");
            assert!(st.frozen.contains("held"));
        }

        // Only after the manual resume does protection act again.
        fx.backend.thaw("held").await.unwrap();
        assert_eq!(fx.protection("held"), None);
        assert!(wait_for(|| fx.protection("held") == Some(ProtectionState::Paused)).await);
        fx.backend.stop("held", true).await.unwrap();
        fx.host.assert_baseline();
    }

    #[tokio::test]
    async fn unsafe_or_failed_pause_changes_nothing_and_is_not_retried() {
        let fx = fixture("overload-unsafe");
        fx.backend.start(&config("leaky", 64), None).await.unwrap();
        fx.host.add_member("leaky", Some("/uid_1047/pid_90"));
        fx.load("leaky", 9000);
        assert!(wait_for(|| fx.protection("leaky") == Some(ProtectionState::PauseFailed)).await);
        let message = fx.protection_message("leaky").await;
        for expected in [
            "Overload detected (9000 tasks near the limit)",
            "outside the instance cgroup",
            "Nothing was changed",
            "stop the instance",
        ] {
            assert!(message.contains(expected), "{message}");
        }
        ticks(6).await;
        {
            let st = fx.host.st();
            assert_eq!(
                st.membership_scans, 1,
                "not retried while the overload lasts"
            );
            assert!(st.frozen.is_empty() && st.signals.is_empty());
        }

        // Healthy again re-arms it; a freeze the kernel does not confirm is withdrawn.
        fx.load("leaky", 1500);
        assert!(wait_for(|| fx.protection("leaky").is_none()).await);
        fx.host.st().members.clear();
        fx.host.st().freeze_stuck.insert("leaky".into());
        fx.load("leaky", 9000);
        assert!(wait_for(|| fx.protection("leaky") == Some(ProtectionState::PauseFailed)).await);
        let message = fx.protection_message("leaky").await;
        assert!(message.contains("withdrawn"), "{message}");
        assert!(fx.host.st().frozen.is_empty());

        // A thaw re-arms it too; processes of others in the cgroup are never frozen.
        {
            let mut st = fx.host.st();
            st.freeze_stuck.clear();
            st.foreign.insert("leaky".into());
        }
        fx.backend.thaw("leaky").await.unwrap();
        assert_eq!(fx.protection("leaky"), None);
        assert!(wait_for(|| fx.protection("leaky") == Some(ProtectionState::PauseFailed)).await);
        let message = fx.protection_message("leaky").await;
        assert!(message.contains("do not belong to the guest"), "{message}");
        assert!(fx.host.st().frozen.is_empty());
        fx.backend.stop("leaky", false).await.unwrap();
        fx.host.assert_baseline();
    }

    #[tokio::test]
    async fn unreadable_counters_warn_and_never_pause() {
        let fx = fixture("overload-blind");
        fx.backend.start(&config("blind", 65), None).await.unwrap();
        fx.host.st().overload_fail.insert("blind".into());
        fx.load("blind", 9000);
        assert!(wait_for(|| fx.protection("blind") == Some(ProtectionState::Unavailable)).await);
        let message = fx.protection_message("blind").await;
        assert!(
            message.contains("cannot check this guest")
                && message.contains("simulated counter failure"),
            "{message}"
        );
        ticks(6).await;
        assert_eq!(fx.protection("blind"), Some(ProtectionState::Unavailable));
        assert_eq!(fx.host.st().membership_scans, 0);

        fx.host.st().overload_fail.clear();
        assert!(wait_for(|| fx.protection("blind") == Some(ProtectionState::Paused)).await);
        fx.backend.stop("blind", false).await.unwrap();
        fx.host.assert_baseline();
    }

    #[tokio::test]
    async fn stale_evidence_or_exited_guests_are_never_paused() {
        // Every probe takes longer than two intervals, so its evidence is stale.
        let fx = fixture_with(
            "overload-stale",
            FakeHost {
                overload_delay: Duration::from_millis(40),
                ..FakeHost::default()
            },
        );
        fx.backend.start(&config("slow", 66), None).await.unwrap();
        fx.load("slow", 9000);
        assert!(wait_for(|| fx.overload_reads("slow") >= 4).await);
        assert_eq!(fx.protection("slow"), Some(ProtectionState::Warning));

        fx.host.kill_instance("slow");
        assert!(wait_for(|| lock(&fx.backend.inner.registry).is_empty()).await);
        fx.host.assert_baseline();
        let st = fx.host.st();
        assert_eq!(st.membership_scans, 0);
        assert!(st.signals.is_empty());
    }

    #[tokio::test]
    async fn guests_of_an_earlier_daemon_run_are_not_monitored() {
        let mut fx = fixture("overload-restart");
        fx.backend
            .start(&config("inherited", 67), None)
            .await
            .unwrap();
        fx.restart();
        fx.load("inherited", 9000);
        ticks(3).await;
        let reads = fx.overload_reads("inherited");
        ticks(6).await;
        assert_eq!(fx.overload_reads("inherited"), reads);
        {
            let mut st = fx.host.st();
            assert_eq!(st.membership_scans, 0);
            assert!(st.frozen.is_empty() && st.signals.is_empty());
            st.mounts.clear();
            st.cgroups.clear();
            st.networks.clear();
        }
        fx.host.kill_instance("inherited");
    }

    #[tokio::test]
    async fn production_detector_tolerates_normal_boot_load() {
        let fx = fixture_with(
            "overload-real",
            FakeHost {
                real_detector: true,
                ..FakeHost::default()
            },
        );
        fx.load("boot", 2025);
        fx.backend.start(&config("boot", 68), None).await.unwrap();
        for tasks in [2025, 1500] {
            fx.load("boot", tasks);
            let reads = fx.overload_reads("boot");
            assert!(wait_for(|| fx.overload_reads("boot") >= reads + 5).await);
        }
        assert!(!matches!(
            fx.protection("boot"),
            Some(ProtectionState::Paused | ProtectionState::PauseFailed)
        ));
        assert!(fx.host.st().frozen.is_empty());
        fx.backend.stop("boot", false).await.unwrap();
        fx.host.assert_baseline();
    }

    // -----------------------------------------------------------------------------------------
    // Guest helpers
    // -----------------------------------------------------------------------------------------

    fn exec_task(fx: &Fixture, id: &str, args: &[&str]) -> tokio::task::JoinHandle<String> {
        let backend = Arc::clone(&fx.backend);
        let id = id.to_string();
        let args: Vec<String> = args.iter().map(ToString::to_string).collect();
        tokio::spawn(async move {
            match backend.exec_in_instance(&id, &args).await {
                Ok((code, stdout, _)) => format!("{code}:{stdout}"),
                Err(err) => format!("error: {err:#}"),
            }
        })
    }

    #[tokio::test]
    async fn exec_is_refused_while_paused_or_unclear() {
        let fx = fixture("exec-paused");
        fx.backend.start(&config("shell", 70), None).await.unwrap();
        assert_eq!(exec_task(&fx, "shell", &["hi"]).await.unwrap(), "0:hi\n");

        fx.backend.freeze("shell").await.unwrap();
        let out = exec_task(&fx, "shell", &["hi"]).await.unwrap();
        assert!(out.contains("is paused; resume (thaw) it first"), "{out}");
        fx.backend.thaw("shell").await.unwrap();

        // A freeze that is requested but not yet confirmed counts as paused.
        fx.host.st().freeze_stuck.insert("shell".into());
        fx.host.set_frozen("shell", true).unwrap();
        let out = exec_task(&fx, "shell", &["hi"]).await.unwrap();
        assert!(out.contains("is paused"), "{out}");
        fx.host.set_frozen("shell", false).unwrap();
        fx.host.st().freeze_stuck.clear();

        // An unreadable freezer is never taken as running, nor as resumed.
        fx.host.st().freezer_unreadable.insert("shell".into());
        let out = exec_task(&fx, "shell", &["hi"]).await.unwrap();
        assert!(
            out.contains("cannot be confirmed. Nothing was started"),
            "{out}"
        );
        let err = err_text(fx.backend.thaw("shell").await.unwrap_err());
        assert!(err.contains("may still be paused"), "{err}");
        fx.host.st().freezer_unreadable.clear();

        fx.load("shell", 9000);
        assert!(wait_for(|| fx.protection("shell") == Some(ProtectionState::Paused)).await);
        let out = exec_task(&fx, "shell", &["hi"]).await.unwrap();
        assert!(
            out.contains("paused automatically because of an overload"),
            "{out}"
        );
        assert_eq!(fx.host.st().helpers, 1, "no helper started while paused");
        fx.backend.stop("shell", false).await.unwrap();
        fx.host.assert_baseline();
    }

    #[tokio::test]
    async fn automatic_pause_does_not_exhaust_boot_helper_retries() {
        let fx = fixture_with(
            "paused-boot",
            FakeHost {
                helper_program: Some("/usr/bin/true"),
                ..FakeHost::default()
            },
        );
        fx.load("boot", 9000);
        fx.backend.start(&config("boot", 72), None).await.unwrap();
        assert!(wait_for(|| fx.protection("boot") == Some(ProtectionState::Paused)).await);
        let inner = &fx.backend.inner;
        let generation = lock(&inner.registry)["boot"].generation;
        spawn_input_unblocker(inner, "boot".into(), generation, Duration::from_millis(2));
        ticks(16).await;
        assert_eq!(fx.host.st().helpers, 0);
        fx.load("boot", 1500);
        fx.backend.thaw("boot").await.unwrap();
        assert!(wait_for(|| fx.host.st().helpers == 1).await);
        fx.backend.stop("boot", false).await.unwrap();
        fx.host.assert_baseline();
    }

    #[tokio::test]
    async fn exec_launch_is_serialized_but_never_blocks_lifecycle_while_running() {
        let fx = fixture_with(
            "exec-lock",
            FakeHost {
                helper_program: Some("/usr/bin/sleep"),
                ..FakeHost::default()
            },
        );
        fx.backend.start(&config("shell", 71), None).await.unwrap();

        // A freeze that completes while exec waits for the lock is seen before launch.
        let op = fx.backend.inner.lock_op("shell").await;
        let pending = exec_task(&fx, "shell", &["0"]);
        ticks(5).await;
        assert_eq!(
            fx.host.st().helpers,
            0,
            "launch waits for the operation lock"
        );
        fx.host.set_frozen("shell", true).unwrap();
        drop(op);
        let out = pending.await.unwrap();
        assert!(out.contains("is paused"), "{out}");
        assert_eq!(fx.host.st().helpers, 0);
        fx.host.set_frozen("shell", false).unwrap();

        // The running helper does not hold the lock: pause, resume and stop stay quick.
        let running = exec_task(&fx, "shell", &["1"]);
        assert!(wait_for(|| fx.host.st().helpers == 1).await);
        let since = Instant::now();
        fx.backend.freeze("shell").await.unwrap();
        fx.backend.thaw("shell").await.unwrap();
        assert!(since.elapsed() < Duration::from_millis(500));
        assert_eq!(running.await.unwrap(), "0:");
        fx.backend.stop("shell", false).await.unwrap();
        fx.host.assert_baseline();
        assert!(lock(&fx.backend.inner.op_locks).is_empty());
    }

    #[tokio::test]
    async fn crash_storm_reaches_launcher_status_and_can_resume() {
        let fx = fixture_with(
            "storm-integrated",
            FakeHost {
                real_detector: true,
                ..FakeHost::default()
            },
        );
        fx.load("storm", 1750);
        fx.backend.start(&config("storm", 69), None).await.unwrap();
        assert!(wait_for(|| fx.overload_reads("storm") >= 2).await);

        // Keep task usage well below the warning threshold. Only new crash
        // handlers should drive the real detector and freezer in this test.
        let handlers = |count| {
            fx.host
                .st()
                .overload
                .get_mut("storm")
                .unwrap()
                .crash_handlers = (1..=count).collect();
        };
        handlers(6);
        assert!(wait_for(|| fx.protection("storm") == Some(ProtectionState::Warning)).await);
        handlers(48);
        assert!(wait_for(|| fx.protection("storm") == Some(ProtectionState::Paused)).await);
        let response = ferrodroid_core::DaemonResponse::InstanceList {
            instances: fx.backend.list_statuses().await.unwrap(),
        };
        let json = serde_json::to_value(response).unwrap();
        let guest = &json["instances"][0];
        assert_eq!(guest["state"], "frozen");
        let alert = &guest["metrics"]["protection"];
        assert_eq!(alert["state"], "paused");
        assert!(alert["message"].as_str().unwrap().contains("crash_dump32"));
        assert!(fx.host.st().signals.is_empty());

        let reads = fx.overload_reads("storm");
        handlers(0);
        fx.backend.thaw("storm").await.unwrap();
        assert!(wait_for(|| fx.overload_reads("storm") > reads).await);
        assert_eq!(
            fx.protection_status("storm").await,
            (InstanceState::Running, None)
        );
        fx.backend.stop("storm", false).await.unwrap();
        fx.host.assert_baseline();
    }

    #[tokio::test]
    async fn guest_never_boots_without_task_budget_or_memory_ceiling() {
        let fx = fixture("contain");
        let limits = ResourceLimits::default();
        fx.host.st().limit_files.insert(
            "storm".into(),
            LimitFiles {
                pids_max: Some("max\n".into()),
                ..LimitFiles::expected(&limits)
            },
        );
        let err = err_text(
            fx.backend
                .start(&config("storm", 56), None)
                .await
                .unwrap_err(),
        );
        assert!(
            err.contains("pids.max must be 8192, but it is unlimited"),
            "{err}"
        );
        assert_eq!(
            fx.host.st().spawns,
            0,
            "nothing boots without a task budget"
        );
        fx.host.assert_baseline();

        fx.host.st().limit_files.insert(
            "storm".into(),
            LimitFiles {
                memory_max: None,
                ..LimitFiles::expected(&limits)
            },
        );
        let err = err_text(
            fx.backend
                .start(&config("storm", 56), None)
                .await
                .unwrap_err(),
        );
        assert!(err.contains("memory.max must be"), "{err}");
        assert_eq!(fx.host.st().spawns, 0);
        fx.host.assert_baseline();

        fx.host.st().limit_files.clear();
        fx.backend.start(&config("storm", 56), None).await.unwrap();
        fx.backend.stop("storm", true).await.unwrap();
        fx.host.assert_baseline();
    }

    #[tokio::test]
    async fn list_samples_pss_once_with_fallback() {
        let fx = fixture("pss");
        for (id, slot) in [("a", 20), ("b", 21), ("c", 22)] {
            fx.backend.start(&config(id, slot), None).await.unwrap();
        }
        {
            let mut st = fx.host.st();
            st.pss_kb.insert("a".into(), 100);
            st.pss_kb.insert("b".into(), 200);
            // "c" reports no PSS (all processes vanished mid-scan) -> memory.current fallback.
            st.pss_scans = 0;
        }
        let list = fx.backend.list_statuses().await.unwrap();
        assert_eq!(
            fx.host.st().pss_scans,
            1,
            "exactly one scan per list request"
        );
        let memory: Vec<(String, u64)> = list
            .iter()
            .map(|s| (s.id.clone(), s.metrics.memory_current_bytes))
            .collect();
        assert_eq!(
            memory,
            vec![
                ("a".into(), 100 * 1024),
                ("b".into(), 200 * 1024),
                ("c".into(), 777)
            ]
        );
        assert!(list.iter().all(|s| s.metrics.cpu_usage_usec == 5));

        fx.host.kill_instance("b");
        let list = fx.backend.list_statuses().await.unwrap();
        if let Some(b) = list.iter().find(|s| s.id == "b") {
            assert_eq!(b.metrics.memory_current_bytes, 0);
            assert_eq!(b.metrics.pid, None);
            assert_ne!(b.state, InstanceState::Running);
        }
        for id in ["a", "c"] {
            fx.backend.stop(id, false).await.unwrap();
        }
        let backend = Arc::clone(&fx.backend);
        assert!(wait_for(|| lock(&backend.inner.registry).is_empty()).await);
        fx.host.assert_baseline();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn slow_accounting_does_not_block_lifecycle_operations() {
        let fx = fixture_with(
            "slow-pss",
            FakeHost {
                sample_delay: Duration::from_millis(400),
                ..FakeHost::default()
            },
        );
        fx.backend.start(&config("busy", 30), None).await.unwrap();
        fx.backend.start(&config("idle", 31), None).await.unwrap();

        let lister = {
            let backend = Arc::clone(&fx.backend);
            tokio::spawn(async move { backend.list_statuses().await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        let began = Instant::now();
        fx.backend.freeze("idle").await.unwrap();
        fx.backend.stop("idle", true).await.unwrap();
        assert!(
            began.elapsed() < Duration::from_millis(300),
            "lifecycle operations waited for PSS sampling"
        );
        assert_eq!(lister.await.unwrap().unwrap().len(), 2);
        fx.backend.stop("busy", true).await.unwrap();
        fx.host.assert_baseline();
    }

    #[tokio::test]
    async fn rejects_invalid_ids_before_touching_the_host() {
        let fx = fixture("invalid");
        for id in ["", "..", "a/b", "x\0y", "über", "-dash"] {
            let mut cfg = config("valid", 40);
            cfg.id = id.to_string();
            assert!(fx.backend.start(&cfg, None).await.is_err(), "{id:?}");
        }
        for slot in [0, 250, u16::MAX] {
            assert!(
                fx.backend
                    .start(&config("valid", slot), None)
                    .await
                    .is_err(),
                "{slot}"
            );
        }
        assert_eq!(fx.host.st().spawns, 0);
        fx.host.assert_baseline();
    }

    // -----------------------------------------------------------------------------------------
    // Recovery from lost log output and daemon restarts
    // -----------------------------------------------------------------------------------------

    #[tokio::test]
    async fn closed_log_stream_does_not_break_start_or_stop() {
        let fx = fixture("closed-log");
        fx.install_template();
        let _log = tracing::subscriber::set_default(crate::log_subscriber(
            crate::tests::closed_log_pipe(),
            tracing_subscriber::EnvFilter::new("trace"),
        ));
        let mut cfg = config("logless", 21);
        cfg.data_template = Some("tpl".into());

        let status = fx.backend.start(&cfg, None).await.unwrap();
        assert_eq!(status.state, InstanceState::Running);
        fx.backend.stop("logless", false).await.unwrap();
        fx.host.assert_baseline();

        // Rollback and exit cleanup log warnings while the stream is closed.
        fx.host.fail("binderfs");
        assert!(fx.backend.start(&cfg, None).await.is_err());
        fx.host.heal();
        assert!(lock(&fx.backend.inner.registry).is_empty());
        fx.host.assert_baseline();

        fx.backend.start(&cfg, None).await.unwrap();
        fx.host.kill_instance("logless");
        let backend = Arc::clone(&fx.backend);
        assert!(wait_for(|| lock(&backend.inner.registry).is_empty()).await);
        fx.host.assert_baseline();
        assert!(!fx.record_path("logless").exists());
    }

    #[tokio::test]
    async fn interrupted_start_or_stop_never_stays_transitional() {
        let fx = fixture("log-panic");
        fx.host.fail("binderfs");
        {
            let _log = panicking_logs();
            let err = fx.backend.start(&config("fragile", 22), None).await;
            assert!(err_text(err.unwrap_err()).contains("lifecycle task failed"));
        }
        // The panic hit the rollback: the instance is Failed and keeps its rootfs mount.
        assert_eq!(
            fx.backend.status("fragile").await.unwrap().state,
            InstanceState::Failed
        );
        assert_eq!(fx.host.st().mounts.len(), 1);
        let blocked = fx.backend.start(&config("fragile", 22), None).await;
        assert!(err_text(blocked.unwrap_err()).contains("run stop to retry"));
        fx.host.heal();
        fx.backend.stop("fragile", false).await.unwrap();
        fx.host.assert_baseline();

        // A stop interrupted after it began must not stay Stopping either.
        fx.backend
            .start(&config("fragile", 22), None)
            .await
            .unwrap();
        fx.host.fail("thaw");
        {
            let _log = panicking_logs();
            assert!(fx.backend.stop("fragile", false).await.is_err());
        }
        assert_eq!(
            fx.backend.status("fragile").await.unwrap().state,
            InstanceState::Failed
        );
        assert_eq!(fx.host.alive_count(), 1, "stop retried later, not skipped");
        fx.host.heal();
        fx.backend.stop("fragile", false).await.unwrap();
        fx.host.assert_baseline();
        assert!(!fx.record_path("fragile").exists());
    }

    #[tokio::test]
    async fn ownership_record_follows_the_entry() {
        use std::os::unix::fs::PermissionsExt;
        let fx = fixture("record");
        let status = fx.backend.start(&config("owned", 23), None).await.unwrap();
        let record = fx.records().load("owned").unwrap().unwrap();
        assert_eq!(record.daemon, fx.backend.inner.token);
        assert_eq!(record.config.network.slot, 23);
        assert_eq!(record.init.map(|p| p.pid), status.metrics.pid);

        // An unconfirmed release keeps the record with the entry.
        fx.host.fail("unmount_rootfs");
        assert!(fx.backend.stop("owned", false).await.is_err());
        assert!(fx.record_path("owned").exists());
        fx.host.heal();
        fx.backend.stop("owned", false).await.unwrap();
        assert!(!fx.record_path("owned").exists());

        // A rolled back start leaves no record.
        fx.host.fail("spawn");
        assert!(fx.backend.start(&config("owned", 23), None).await.is_err());
        fx.host.heal();
        assert!(!fx.record_path("owned").exists());

        // Without a record a restarted daemon could not see the guest: refuse to start.
        if nix::unistd::geteuid().is_root() {
            return; // Root ignores the directory permissions this check relies on.
        }
        let dir = fx.root.join("run/lifecycle");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        let err = fx
            .backend
            .start(&config("owned", 23), None)
            .await
            .unwrap_err();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let text = err_text(err);
        assert!(text.contains("cannot record ownership"), "{text}");
        assert!(
            text.contains("all acquired resources were released"),
            "{text}"
        );
        assert!(lock(&fx.backend.inner.registry).is_empty());
        assert_eq!(fx.host.st().spawns, 1, "nothing spawned without a record");
        fx.host.assert_baseline();
    }

    #[tokio::test]
    async fn restart_with_live_guest_blocks_conflicting_operations() {
        let mut fx = fixture("restart-live");
        fx.install_template();
        let mut cfg = config("survivor", 3);
        cfg.data_template = Some("tpl".into());
        let before = fx.backend.start(&cfg, None).await.unwrap();
        fx.restart();

        let listed = fx.backend.list_statuses().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "survivor");
        assert_eq!(listed[0].state, InstanceState::Failed);
        let recovery = listed[0].recovery.as_deref().unwrap();
        assert!(recovery.contains("survivor") && recovery.contains("reboot"));
        assert!(before.recovery.is_none());
        assert_eq!(
            fx.backend.status("survivor").await.unwrap().recovery,
            listed[0].recovery
        );
        assert_eq!(listed[0].ip_address, "10.177.0.5");
        assert_eq!(listed[0].metrics.pid, before.metrics.pid);
        assert_eq!(
            fx.backend.status("survivor").await.unwrap().state,
            InstanceState::Failed
        );

        let backend = &fx.backend;
        assert_leftover_error(
            backend.start(&cfg, None).await,
            "cannot start: instance `survivor`",
        );
        let text = assert_leftover_error(backend.stop("survivor", false).await, "cannot stop");
        assert!(text.contains("network slot 3 stays reserved"), "{text}");
        assert!(
            text.contains("3 of its file systems are still mounted"),
            "{text}"
        );
        assert!(text.contains("its Android init is still running"), "{text}");
        assert!(!text.contains("sudo"), "{text}");
        assert_leftover_error(backend.stop("survivor", true).await, "cannot stop");
        assert_leftover_error(backend.freeze("survivor").await, "cannot freeze");
        assert_leftover_error(backend.thaw("survivor").await, "cannot thaw");
        assert_leftover_error(
            backend
                .exec_in_instance("survivor", &["true".to_string()])
                .await,
            "cannot run a command",
        );
        assert_leftover_error(
            backend.start(&config("other", 3), None).await,
            "cannot start instance `other` on network slot 3",
        );
        {
            let st = fx.host.st();
            assert!(st.signals.is_empty(), "never signal an unowned guest");
            assert!(st.frozen.is_empty());
            assert_eq!(st.spawns, 1);
            assert_eq!(st.mounts.len(), 3);
            assert!(st.cgroups.contains("survivor"));
            assert!(st.networks.contains(&3));
        }
        assert_eq!(fx.host.alive_count(), 1);
        assert!(fx.record_path("survivor").exists());

        // Guests on other slots are unaffected.
        fx.backend.start(&config("fresh", 4), None).await.unwrap();
        fx.backend.stop("fresh", false).await.unwrap();

        // Recovery step by step as the message describes: the processes go first ...
        fx.host.kill_instance("survivor");
        let text = assert_leftover_error(fx.backend.stop("survivor", false).await, "cannot stop");
        assert!(text.contains("still mounted"), "{text}");
        assert!(!text.contains("init is still running"), "{text}");
        // ... then the mounts. The kernel removes the veth with the network namespace.
        {
            let mut st = fx.host.st();
            st.mounts.clear();
            st.cgroups.remove("survivor");
            st.networks.remove(&3);
        }
        assert!(fx.backend.list_statuses().await.unwrap().is_empty());
        assert!(fx.record_path("survivor").exists(), "listing never prunes");
        fx.backend.start(&cfg, None).await.unwrap();
        let record = fx.records().load("survivor").unwrap().unwrap();
        assert_eq!(record.daemon, fx.backend.inner.token);
        fx.backend.stop("survivor", false).await.unwrap();
        fx.host.assert_baseline();
        assert!(!fx.record_path("survivor").exists());
    }

    #[tokio::test]
    async fn restart_after_guest_exit_drops_stale_record() {
        let mut fx = fixture("restart-stale");
        fx.backend.start(&config("gone", 6), None).await.unwrap();
        fx.restart();
        // The guest died while no daemon was running; the kernel released its namespaces.
        fx.host.kill_instance("gone");
        {
            let mut st = fx.host.st();
            st.mounts.clear();
            st.cgroups.clear();
            st.networks.clear();
        }
        assert!(fx.backend.list_statuses().await.unwrap().is_empty());
        let err = fx.backend.status("gone").await.unwrap_err();
        assert!(err_text(err).contains("not active"));
        let err = fx.backend.stop("gone", false).await.unwrap_err();
        assert_eq!(err_text(err), "instance `gone` is not running");
        assert!(!fx.record_path("gone").exists(), "stale record dropped");
        fx.backend.start(&config("gone", 6), None).await.unwrap();
        fx.backend.stop("gone", false).await.unwrap();
        fx.host.assert_baseline();
    }

    #[tokio::test]
    async fn unreadable_record_blocks_starts_until_removed() {
        let fx = fixture("corrupt");
        fx.plant_record("mystery", b"{");

        let text = assert_leftover_error(
            fx.backend.start(&config("other", 8), None).await,
            "network slot conflict cannot be ruled out",
        );
        assert!(text.contains("ownership record cannot be used"), "{text}");
        assert!(!text.contains("delete"), "{text}");
        assert_leftover_error(fx.backend.stop("mystery", true).await, "cannot stop");
        let listed = fx.backend.list_statuses().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].state, InstanceState::Failed);
        assert!(
            fx.record_path("mystery").exists(),
            "never removed automatically"
        );
        assert_eq!(fx.host.st().spawns, 0);

        std::fs::remove_file(fx.record_path("mystery")).unwrap();
        fx.backend.start(&config("other", 8), None).await.unwrap();
        fx.backend.stop("other", false).await.unwrap();
        fx.host.assert_baseline();
    }

    #[tokio::test]
    async fn leftover_mounts_without_record_block_only_their_instance() {
        let fx = fixture("no-record");
        let mount = fx.root.join("run/instances/legacy/rootfs");
        fx.host.st().mounts.insert(mount.clone());

        assert_leftover_error(
            fx.backend.start(&config("legacy", 9), None).await,
            "cannot start: instance `legacy`",
        );
        let text = assert_leftover_error(fx.backend.stop("legacy", false).await, "cannot stop");
        assert!(
            text.contains("1 of its file systems is still mounted"),
            "{text}"
        );
        assert!(!text.contains(mount.to_str().unwrap()), "{text}");
        assert_eq!(fx.host.st().spawns, 0);
        assert!(fx.backend.list_statuses().await.unwrap().is_empty());
        let err = fx.backend.stop("nobody", false).await.unwrap_err();
        assert_eq!(err_text(err), "instance `nobody` is not running");

        fx.backend
            .start(&config("neighbour", 9), None)
            .await
            .unwrap();
        fx.backend.stop("neighbour", false).await.unwrap();
        fx.host.st().mounts.remove(&mount);
        fx.backend.start(&config("legacy", 9), None).await.unwrap();
        fx.backend.stop("legacy", false).await.unwrap();
        fx.host.assert_baseline();
    }

    #[tokio::test]
    async fn unverifiable_records_block_starts_and_listing() {
        use std::os::unix::fs::PermissionsExt;
        let fx = fixture("scan-closed");
        fx.backend.start(&config("owned", 10), None).await.unwrap();
        let dir = fx.root.join("run/lifecycle");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        let err = assert_safe_advice(fx.backend.list_statuses().await, "cannot list instances");
        assert!(err.contains("open to other users"), "{err}");
        let err = assert_safe_advice(
            fx.backend.start(&config("other", 11), None).await,
            "cannot start: the guest ownership records",
        );
        assert!(err.contains("cannot be ruled out"), "{err}");
        // An instance without an entry cannot be proven absent either.
        assert_leftover_error(fx.backend.stop("nobody", false).await, "cannot stop");
        assert_eq!(fx.host.st().spawns, 1);
        // Owned instances stay controllable.
        fx.backend.stop("owned", false).await.unwrap();

        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(dir.join("stray.txt"), b"").unwrap();
        let err = assert_safe_advice(fx.backend.list_statuses().await, "cannot list instances");
        assert!(err.contains("unexpected entry"), "{err}");
        assert_safe_advice(
            fx.backend.start(&config("other", 11), None).await,
            "cannot start",
        );
        std::fs::remove_file(dir.join("stray.txt")).unwrap();
        assert!(fx.backend.list_statuses().await.unwrap().is_empty());
        fx.backend.start(&config("other", 11), None).await.unwrap();
        fx.backend.stop("other", false).await.unwrap();
        fx.host.assert_baseline();
    }

    #[tokio::test]
    async fn unreadable_host_state_never_counts_as_absent() {
        let mut fx = fixture("unreadable-state");
        fx.backend.start(&config("hazy", 12), None).await.unwrap();
        fx.restart();
        // The guest is gone, but its host state cannot be read.
        fx.host.kill_instance("hazy");
        {
            let mut st = fx.host.st();
            st.mounts.clear();
            st.cgroups.clear();
            st.networks.clear();
            st.unreadable.insert("hazy".into());
            st.unreadable.insert("legacy".into());
        }
        let text = assert_leftover_error(fx.backend.stop("hazy", false).await, "cannot stop");
        assert!(text.contains("its mounts cannot be checked"), "{text}");
        assert!(
            fx.record_path("hazy").exists(),
            "never pruned on unknown state"
        );
        assert_leftover_error(
            fx.backend.start(&config("next", 12), None).await,
            "cannot start instance `next` on network slot 12",
        );
        // Without a record, unreadable state still blocks that instance.
        assert_leftover_error(
            fx.backend.start(&config("legacy", 13), None).await,
            "cannot start: instance `legacy`",
        );
        assert_eq!(fx.host.st().spawns, 1);

        fx.host.st().unreadable.clear();
        let err = fx.backend.stop("hazy", false).await.unwrap_err();
        assert_eq!(err_text(err), "instance `hazy` is not running");
        assert!(!fx.record_path("hazy").exists());
        fx.backend.start(&config("legacy", 13), None).await.unwrap();
        fx.backend.stop("legacy", false).await.unwrap();
        fx.host.assert_baseline();
    }

    #[tokio::test]
    async fn invalid_record_slot_is_never_used() {
        let fx = fixture("bad-slot");
        let mut record = OwnershipRecord::new("earlier-run", &config("odd", 14), None);
        record.config.network.slot = 0;
        fx.plant_record("odd", &serde_json::to_vec(&record).unwrap());
        let text = assert_leftover_error(
            fx.backend.start(&config("other", 14), None).await,
            "network slot conflict cannot be ruled out",
        );
        assert!(text.contains("invalid network slot"), "{text}");
        let listed = fx.backend.list_statuses().await.unwrap();
        assert_eq!(
            listed[0].ip_address, "",
            "an invalid slot is never reported"
        );
        assert!(fx.record_path("odd").exists());
    }

    // -----------------------------------------------------------------------------------------
    // Helpers
    // -----------------------------------------------------------------------------------------

    #[test]
    fn parses_proc_stat_with_hostile_comm() {
        let stat = "4242 (we ird) (x) S 1 4242 4242 0 -1 4194560 100 0 0 0 1 2 0 0 20 0 1 0 987654 1000 10";
        assert_eq!(parse_proc_stat(stat), Some(('S', 987654)));
        assert_eq!(parse_proc_stat("garbage"), None);
        assert_eq!(parse_proc_stat("1 (a) R 1 2"), None);
    }

    #[test]
    fn slot_keys_follow_ip_assignment() {
        // Slots that would share an IP share one reservation key.
        assert_eq!(slot_key(7), slot_key(257));
        assert_ne!(slot_key(7), slot_key(8));
        assert!(validate_slot(1).is_ok());
        assert!(validate_slot(249).is_ok());
        assert!(validate_slot(0).is_err());
        assert!(validate_slot(250).is_err());
    }

    #[test]
    fn validates_instance_ids() {
        for ok in ["inst-1a2b3c4d", "game_1", "Game2"] {
            assert!(validate_instance_id(ok).is_ok(), "{ok}");
        }
        let long = "a".repeat(validation::MAX_INSTANCE_ID_LEN + 1);
        for bad in ["", ".", "..", "a/b", "a b", "-x", long.as_str()] {
            assert!(validate_instance_id(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn selects_translation_overlay_by_preference() {
        let root = std::env::temp_dir().join(format!("ferrodroid-overlays-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let paths = FerroPaths::from_root(root.join("data"), root.join("run"));
        let mut cfg = config("arm", 1);
        cfg.enable_arm_translation = true;
        assert_eq!(
            props::build_android_props(&cfg, None, false, true)["ro.dalvik.vm.native.bridge"],
            "libhoudini.so"
        );
        assert_eq!(
            props::build_android_props(&cfg, None, false, false)["ro.dalvik.vm.native.bridge"],
            "libndk_translation.so"
        );
        assert!(select_translation_overlays(&paths, &cfg).is_empty());

        std::fs::create_dir_all(paths.overlays_dir().join("libndk_translation")).unwrap();
        assert_eq!(
            select_translation_overlays(&paths, &cfg),
            vec![paths.overlays_dir().join("libndk_translation")]
        );
        std::fs::create_dir_all(paths.overlays_dir().join("libhoudini")).unwrap();
        assert_eq!(
            select_translation_overlays(&paths, &cfg),
            vec![paths.overlays_dir().join("libhoudini")]
        );
        cfg.extra_props.insert(
            "ro.dalvik.vm.native.bridge".into(),
            "libndk_translation.so".into(),
        );
        assert_eq!(
            select_translation_overlays(&paths, &cfg),
            vec![paths.overlays_dir().join("libndk_translation")]
        );
        cfg.enable_arm_translation = false;
        assert!(select_translation_overlays(&paths, &cfg).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn identity_tracks_a_real_process_and_signals_only_it() {
        let proc_root = Path::new("/proc");
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep");
        let identity = ProcIdentity::capture(proc_root, child.id()).expect("identity");
        assert!(identity.is_alive(proc_root));

        // A recycled PID (different start time) must never be signalled.
        let stale = ProcIdentity {
            pid: identity.pid,
            start_ticks: identity.start_ticks + 1,
        };
        assert!(!stale.is_alive(proc_root));
        signal_process(proc_root, &stale, Signal::SIGKILL).unwrap();
        assert!(identity.is_alive(proc_root));

        signal_process(proc_root, &identity, Signal::SIGKILL).unwrap();
        // Zombie until reaped: no longer counts as alive.
        let deadline = Instant::now() + Duration::from_secs(5);
        while identity.is_alive(proc_root) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!identity.is_alive(proc_root));
        child.wait().unwrap();
        signal_process(proc_root, &identity, Signal::SIGKILL).unwrap();
    }

    #[test]
    fn pipe_reads_are_bounded_and_detect_eof() {
        let (read_end, write_end) = nix::unistd::pipe2(OFlag::O_CLOEXEC).unwrap();
        nix::unistd::write(&write_end, b"\x01\x02\x03\x04error text").unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut pid = [0u8; 4];
        assert_eq!(read_full(&read_end, &mut pid, deadline).unwrap(), 4);
        assert_eq!(pid, [1, 2, 3, 4]);
        drop(write_end);
        let mut rest = Vec::new();
        read_to_end_limited(&read_end, &mut rest, deadline).unwrap();
        assert_eq!(rest, b"error text");

        let (read_end, _write_end) = nix::unistd::pipe2(OFlag::O_CLOEXEC).unwrap();
        let short = Instant::now() + Duration::from_millis(30);
        let err = read_to_end_limited(&read_end, &mut Vec::new(), short).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    #[tokio::test]
    async fn guest_helpers_must_join_before_exec() {
        let dir = std::env::temp_dir().join(format!("fd-helper-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let file = dir.join("cgroup.procs");
        let mut command = tokio::process::Command::new("/usr/bin/true");
        constrain_helper(&mut command, &file).unwrap();
        assert!(command.status().await.is_err());
        std::fs::write(&file, b"").unwrap();
        assert!(command.status().await.unwrap().success());
        assert_eq!(std::fs::read(&file).unwrap(), b"0");
        std::fs::remove_file(file).unwrap();
        std::fs::remove_dir(dir).unwrap();
        let guest = guest_command("test", 42).unwrap();
        assert!(guest.as_std().get_args().any(|arg| arg == "-C"));
    }

    #[test]
    fn cgroup_self_attach_writes_zero() {
        let file = std::env::temp_dir().join(format!("ferrodroid-procs-{}", std::process::id()));
        std::fs::write(&file, b"").unwrap();
        let path = CString::new(file.as_os_str().as_bytes()).unwrap();
        assert!(attach_self_to_cgroup(&path));
        assert_eq!(std::fs::read(&file).unwrap(), b"0");
        std::fs::remove_file(&file).unwrap();
        assert!(!attach_self_to_cgroup(&path));
    }
}

//! Process identity as the host reports it: which boot this run belongs to, when a process
//! started, and who its parent is. The lifecycle markers of #1071 record these so an orphan
//! left by a daemon that died mid-call can be proved dead later, which makes every reading
//! here `None` rather than a guess wherever the platform cannot answer.

/// The identifier of the running boot, which no two boots share. `None` where it cannot be
/// read: a marker then has no reboot proof and is kept.
pub(crate) fn boot_id() -> Option<String> { imp::boot_id() }

/// When a process started, to tell a reused pid from the one recorded. The unit is the
/// platform's own — clock ticks since boot on Linux, microseconds since the epoch on macOS —
/// and is only ever compared against another reading from the same host and boot.
pub(crate) fn start_time(pid: libc::pid_t) -> Option<u64> { imp::start_time(pid) }

/// The parent of a process, for the ancestry walk that classifies cgroup members.
/// `None`: no such process, or no parent to name.
pub(crate) fn parent(pid: libc::pid_t) -> Option<libc::pid_t> { imp::parent(pid) }

#[cfg(target_os = "linux")]
mod imp {
    pub(super) fn boot_id() -> Option<String> {
        let value = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?.trim().to_owned();
        (!value.is_empty()).then_some(value)
    }

    /// A field of `/proc/<pid>/stat`, counting from the one after the last `)` so a comm
    /// holding spaces or parentheses cannot shift the offset. `None`: no such process.
    fn stat_field<T: std::str::FromStr>(pid: libc::pid_t, field: usize) -> Option<T> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        stat.rsplit_once(')')?.1.split_whitespace().nth(field - 3)?.parse().ok()
    }

    /// Field 22 of `/proc/<pid>/stat`: clock ticks since boot.
    pub(super) fn start_time(pid: libc::pid_t) -> Option<u64> { stat_field(pid, 22) }
    /// Field 4 of `/proc/<pid>/stat`.
    pub(super) fn parent(pid: libc::pid_t) -> Option<libc::pid_t> { stat_field(pid, 4) }
}

#[cfg(target_os = "macos")]
mod imp {
    /// `kern.bootsessionuuid`: a fresh uuid for every boot, the nearest equivalent of
    /// Linux's `boot_id`. A truncated or empty answer is no identity.
    pub(super) fn boot_id() -> Option<String> {
        let mut buffer = [0u8; 64];
        let mut length = buffer.len();
        // SAFETY: the kernel writes at most `length` bytes of the sysctl's value into
        // `buffer` and updates `length` with how many it wrote; no new value is set.
        let read = unsafe {
            libc::sysctlbyname(c"kern.bootsessionuuid".as_ptr(), buffer.as_mut_ptr().cast(),
                &mut length, std::ptr::null_mut(), 0)
        };
        if read != 0 || length > buffer.len() { return None; }
        let value = std::str::from_utf8(&buffer[..length]).ok()?.trim_end_matches('\0').trim().to_owned();
        (!value.is_empty()).then_some(value)
    }

    /// The kernel's BSD record for a process. `None` where the process is gone, or where
    /// the call answered with anything short of the whole structure.
    fn bsd_info(pid: libc::pid_t) -> Option<libc::proc_bsdinfo> {
        let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
        let wanted = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        // SAFETY: `info` is one whole `proc_bsdinfo` and `wanted` its size, so the kernel
        // cannot write past it; the return is the byte count it did write.
        let written = unsafe {
            libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, info.as_mut_ptr().cast(), wanted)
        };
        // SAFETY: a full-size answer means the kernel initialised every field.
        (written == wanted).then(|| unsafe { info.assume_init() })
    }

    /// Microseconds since the epoch, from the pair the kernel records at process creation.
    pub(super) fn start_time(pid: libc::pid_t) -> Option<u64> {
        let info = bsd_info(pid)?;
        info.pbi_start_tvsec.checked_mul(1_000_000)?.checked_add(info.pbi_start_tvusec)
    }

    pub(super) fn parent(pid: libc::pid_t) -> Option<libc::pid_t> {
        libc::pid_t::try_from(bsd_info(pid)?.pbi_ppid).ok().filter(|parent| *parent > 0)
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod imp {
    pub(super) fn boot_id() -> Option<String> { None }
    pub(super) fn start_time(_pid: libc::pid_t) -> Option<u64> { None }
    pub(super) fn parent(_pid: libc::pid_t) -> Option<libc::pid_t> { None }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Identity must separate one process from another and not drift between readings of the
    /// same one: a marker records a start time that a later pass compares against.
    #[test]
    fn own_start_time_is_stable_and_differs_from_a_child() {
        let own = unsafe { libc::getpid() };
        let mine = start_time(own).expect("this process must have a start time");
        assert_eq!(start_time(own), Some(mine), "when a process started cannot change");
        // Clock ticks are the Linux unit, so leave one behind before spawning: a child of the
        // same tick would be indistinguishable from its parent by age alone.
        std::thread::sleep(std::time::Duration::from_millis(20));
        let mut child = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let spawned = child.id() as libc::pid_t;
        assert_ne!(start_time(spawned), None, "a running child must have a start time");
        assert_ne!(start_time(spawned), Some(mine), "a child must not read as its parent");
        assert_eq!(parent(spawned), Some(own), "the child's parent is this process");
        child.kill().unwrap();
        child.wait().unwrap();
        // No pid can reach this, so nothing may be claimed about it.
        assert_eq!(start_time(libc::pid_t::MAX), None);
        assert_eq!(parent(libc::pid_t::MAX), None);
    }

    /// The reboot proof of #1071 needs an identifier the host really gives, the same for
    /// every reading within the boot.
    #[test]
    fn boot_id_is_present_and_stable() {
        let first = boot_id().expect("the host must report which boot this is");
        assert!(!first.is_empty(), "an empty boot identity proves nothing");
        assert_eq!(boot_id(), Some(first), "the boot identity cannot change under us");
    }

    /// The move off `/proc` must not change the recorded value or its unit: field 22 of
    /// `/proc/<pid>/stat`, counted after the last `)`.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_start_time_is_the_twenty_second_stat_field() {
        let own = unsafe { libc::getpid() };
        let stat = std::fs::read_to_string(format!("/proc/{own}/stat")).unwrap();
        let field: u64 = stat.rsplit_once(')').unwrap().1.split_whitespace().nth(22 - 3).unwrap().parse().unwrap();
        assert_eq!(start_time(own), Some(field));
    }
}

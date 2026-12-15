//! The executable is the sole owner of the process scheduling and memory
//! policy. Library users retain control over their own execution environment.
use std::io;

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct Settings {
    pub cpu: usize,
    pub fifo_priority: i32,
}

#[cfg(target_os = "linux")]
pub fn preempt_rt() -> bool {
    std::fs::read_to_string("/sys/kernel/realtime").is_ok_and(|s| s.trim() == "1")
}

#[cfg(not(target_os = "linux"))]
pub fn preempt_rt() -> bool {
    false
}

#[cfg(target_os = "linux")]
pub struct Guard {
    original_cpus: libc::cpu_set_t,
    previous_policy: i32,
    previous_params: libc::sched_param,
    pinned: bool,
    locked: bool,
    scheduled: bool,
}

#[cfg(target_os = "linux")]
impl Guard {
    pub fn enter(settings: Settings) -> io::Result<Self> {
        if !preempt_rt() {
            return Err(io::Error::other(
                "PREEMPT_RT required (/sys/kernel/realtime must read 1)",
            ));
        }
        let size = std::mem::size_of::<libc::cpu_set_t>();
        if settings.cpu >= libc::CPU_SETSIZE as usize || !(1..=99).contains(&settings.fifo_priority)
        {
            return Err(io::Error::other("invalid CPU or FIFO priority"));
        }
        // SAFETY: pid 0 addresses only the caller thread. All CPU indices
        // are checked before passing them to libc's bitset macros. The
        // initialized local objects live across their respective syscalls.
        unsafe {
            let mut guard = Self {
                original_cpus: std::mem::zeroed(),
                previous_params: std::mem::zeroed(),
                previous_policy: libc::sched_getscheduler(0),
                pinned: false,
                locked: false,
                scheduled: false,
            };
            if guard.previous_policy < 0
                || libc::sched_getparam(0, &mut guard.previous_params) != 0
                || libc::sched_getaffinity(0, size, &mut guard.original_cpus) != 0
            {
                return Err(io::Error::last_os_error());
            }
            if !libc::CPU_ISSET(settings.cpu, &guard.original_cpus) {
                return Err(io::Error::other("CPU outside the allowed affinity mask"));
            }
            let mut cpus = std::mem::zeroed();
            libc::CPU_SET(settings.cpu, &mut cpus);
            if libc::sched_setaffinity(0, size, &cpus) != 0 {
                return Err(io::Error::last_os_error());
            }
            guard.pinned = true;
            if libc::mlockall(libc::MCL_CURRENT | libc::MCL_FUTURE) != 0 {
                return Err(io::Error::last_os_error());
            }
            guard.locked = true;
            let params = libc::sched_param {
                sched_priority: settings.fifo_priority,
            };
            if libc::sched_setscheduler(0, libc::SCHED_FIFO, &params) != 0 {
                return Err(io::Error::last_os_error());
            }
            guard.scheduled = true;
            let mut observed = std::mem::zeroed();
            if libc::sched_getscheduler(0) != libc::SCHED_FIFO
                || libc::sched_getparam(0, &mut observed) != 0
                || observed.sched_priority != settings.fifo_priority
                || libc::sched_getaffinity(0, size, &mut cpus) != 0
                || libc::CPU_COUNT(&cpus) != 1
                || !libc::CPU_ISSET(settings.cpu, &cpus)
            {
                return Err(io::Error::other("real-time policy readback failed"));
            }
            Ok(guard)
        }
    }

    fn restore(&mut self) -> io::Result<()> {
        // SAFETY: use the policy/affinity captured on entry. The CLI runs
        // the entire cycle loop and tears down on the same thread.
        unsafe {
            if self.scheduled {
                if libc::sched_setscheduler(0, self.previous_policy, &self.previous_params) != 0 {
                    return Err(io::Error::last_os_error());
                }
                self.scheduled = false;
            }
            if self.locked {
                if libc::munlockall() != 0 {
                    return Err(io::Error::last_os_error());
                }
                self.locked = false;
            }
            if self.pinned {
                if libc::sched_setaffinity(
                    0,
                    std::mem::size_of_val(&self.original_cpus),
                    &self.original_cpus,
                ) != 0
                {
                    return Err(io::Error::last_os_error());
                }
                self.pinned = false;
            }
        }
        Ok(())
    }

    pub fn finish(mut self) -> io::Result<()> {
        self.restore()
    }
}

#[cfg(target_os = "linux")]
impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

#[cfg(not(target_os = "linux"))]
pub struct Guard;

#[cfg(not(target_os = "linux"))]
impl Guard {
    pub fn enter(_: Settings) -> io::Result<Self> {
        Err(io::Error::other("PREEMPT_RT requires Linux"))
    }
    pub fn finish(self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(unix)]
pub fn now_ns() -> io::Result<u64> {
    // SAFETY: CLOCK_MONOTONIC writes a timespec on success.
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64)
}

#[cfg(not(unix))]
pub fn now_ns() -> io::Result<u64> {
    Err(io::Error::other("host pacing requires Unix"))
}

#[cfg(target_os = "linux")]
pub fn sleep_until(target: u64) -> io::Result<()> {
    let until = libc::timespec {
        tv_sec: (target / 1_000_000_000)
            .try_into()
            .map_err(|_| io::Error::other("timer range"))?,
        tv_nsec: (target % 1_000_000_000) as _,
    };
    loop {
        // SAFETY: the kernel only reads until. Absolute sleeps restart at
        // the same target on EINTR and do not use a remaining-time buffer.
        let rc = unsafe {
            libc::clock_nanosleep(
                libc::CLOCK_MONOTONIC,
                libc::TIMER_ABSTIME,
                &until,
                std::ptr::null_mut(),
            )
        };
        match rc {
            0 => return Ok(()),
            libc::EINTR => continue,
            e => return Err(io::Error::from_raw_os_error(e)),
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub fn sleep_until(target: u64) -> io::Result<()> {
    let delay = target.saturating_sub(now_ns()?);
    if delay > 0 {
        std::thread::sleep(std::time::Duration::from_nanos(delay));
    }
    Ok(())
}

/// No allocation on sample insertion. Quantiles are conservative microsecond
/// bucket upper bounds. The overflow bucket reports the observed maximum.
#[derive(Default)]
pub struct Distribution {
    buckets: Vec<u64>,
    samples: u64,
    max_ns: u64,
}

impl Distribution {
    pub fn new() -> Self {
        Self {
            buckets: vec![0; 4097],
            ..Self::default()
        }
    }
    pub fn record(&mut self, ns: u64) {
        let slot = (ns / 1000).min(4096) as usize;
        self.buckets[slot] += 1;
        self.samples += 1;
        self.max_ns = self.max_ns.max(ns);
    }
    fn quantile(&self, permille: u64) -> Option<u64> {
        if self.samples == 0 {
            return None;
        }
        let rank = (u128::from(self.samples) * u128::from(permille)).div_ceil(1000);
        let mut seen = 0;
        for (i, n) in self.buckets.iter().enumerate() {
            seen += *n;
            if u128::from(seen) >= rank {
                return Some(if i == 4096 {
                    self.max_ns
                } else {
                    self.max_ns.min((i as u64 + 1) * 1000 - 1)
                });
            }
        }
        None
    }
    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "samples": self.samples, "bucket_ns": 1000, "max_ns": self.max_ns,
            "p50_ns": self.quantile(500), "p99_ns": self.quantile(990),
            "p999_ns": self.quantile(999), "overflow": self.buckets[4096],
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn histogram_bounds_overflow_and_nearest_rank() {
        let mut h = Distribution::new();
        assert!(h.quantile(500).is_none());
        for _ in 0..990 {
            h.record(1000);
        }
        for _ in 0..9 {
            h.record(2999);
        }
        h.record(8_000_000);
        assert_eq!(h.quantile(990), Some(1999));
        assert_eq!(h.quantile(999), Some(2999));
        assert_eq!(h.quantile(1000), Some(8_000_000));
    }

    #[cfg(unix)]
    #[test]
    fn sleep_uses_an_absolute_monotonic_deadline() {
        let end = now_ns().unwrap() + 1_000_000;
        sleep_until(end).unwrap();
        assert!(now_ns().unwrap() >= end);
        sleep_until(end).unwrap();
    }
}

//! Optional placement for workers with more allowed CPUs than CPU quota.
//! Apply before creating executor threads so the VMMs inherit the same mask.
use anyhow::Result;

pub(crate) fn configure() -> Result<()> {
    let Some(value) = std::env::var_os("ZIPCI_CPU_AFFINITY") else {
        return Ok(());
    };
    anyhow::ensure!(value == "quota", "expected ZIPCI_CPU_AFFINITY=quota");
    #[cfg(target_os = "linux")]
    {
        use anyhow::Context;
        linux::restrict(std::thread::available_parallelism()?.get())
            .context("setting worker CPU affinity")
    }
    #[cfg(not(target_os = "linux"))]
    anyhow::bail!("worker CPU affinity requires Linux")
}

#[cfg(any(target_os = "linux", test))]
fn select(
    allowed: Vec<usize>,
    budget: usize,
    mut siblings: impl FnMut(usize) -> Option<String>,
) -> Option<Vec<usize>> {
    if allowed.len() <= budget {
        return None;
    }
    // Use one thread from each physical core before filling sibling slots.
    // Without sysfs topology, keep the kernel's CPU numbering order.
    let mut cores = std::collections::BTreeSet::new();
    let (first, rest): (Vec<_>, Vec<_>) = allowed
        .into_iter()
        .partition(|&cpu| siblings(cpu).is_none_or(|key| cores.insert(key)));
    Some(first.into_iter().chain(rest).take(budget).collect())
}

#[cfg(target_os = "linux")]
mod linux {
    use std::{fs, io, mem::size_of};

    const SIZE: usize = size_of::<libc::cpu_set_t>();

    fn current_mask() -> io::Result<libc::cpu_set_t> {
        // SAFETY: an empty CPU mask has all bits zero. PID 0 targets the
        // calling thread and the buffer has exactly SIZE writable bytes.
        let mut mask: libc::cpu_set_t = unsafe { std::mem::zeroed() };
        if unsafe { libc::sched_getaffinity(0, SIZE, &mut mask) } != 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINVAL) {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "kernel CPU mask exceeds cpu_set_t capacity",
                ));
            }
            return Err(err);
        }
        Ok(mask)
    }

    pub(super) fn restrict(budget: usize) -> io::Result<()> {
        let mut mask = current_mask()?;
        let allowed = (0..SIZE * 8)
            // SAFETY: the CPU index is bounded by the bit capacity of mask.
            .filter(|&cpu| unsafe { libc::CPU_ISSET(cpu, &mask) })
            .collect();
        let Some(cpus) = super::select(allowed, budget, |cpu| {
            fs::read_to_string(format!(
                "/sys/devices/system/cpu/cpu{cpu}/topology/thread_siblings_list"
            ))
            .ok()
        }) else {
            return Ok(());
        };
        // SAFETY: all indices came from this thread's existing mask. The
        // kernel copies SIZE bytes before returning.
        unsafe {
            libc::CPU_ZERO(&mut mask);
            for cpu in cpus {
                libc::CPU_SET(cpu, &mut mask);
            }
            if libc::sched_setaffinity(0, SIZE, &mask) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    #[test]
    fn children_inherit_a_subset_of_allowed_cpus() {
        // Never narrow the mask of a test harness thread.
        std::thread::spawn(|| {
            let allowed = current_mask().unwrap();
            restrict(1).unwrap();
            let child = std::thread::spawn(current_mask).join().unwrap().unwrap();
            // SAFETY: both masks have SIZE bytes and indices stay in bounds.
            unsafe {
                assert_eq!(libc::CPU_COUNT(&child), 1);
                for cpu in 0..SIZE * 8 {
                    if libc::CPU_ISSET(cpu, &child) {
                        assert!(libc::CPU_ISSET(cpu, &allowed));
                    }
                }
            }
        })
        .join()
        .unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserve_smaller_masks_and_spread_over_allowed_cores() {
        let allowed = vec![2, 3, 5, 6, 7, 12];
        let siblings = |cpu: usize| Some((cpu / 2).to_string());
        assert_eq!(select(allowed.clone(), 6, |_| unreachable!()), None);
        assert_eq!(select(allowed.clone(), 8, |_| unreachable!()), None);
        assert_eq!(select(allowed.clone(), 3, siblings), Some(vec![2, 5, 6]));
        assert_eq!(
            select(allowed.clone(), 5, siblings),
            Some(vec![2, 5, 6, 12, 3])
        );
        assert_eq!(select(allowed, 3, |_| None), Some(vec![2, 3, 5]));
    }
}
